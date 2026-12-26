// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The debug session: the source of its clients, and for each client the debugger realm, the
//! adapter evaluated in it, and the state the host functions share.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::future::Future;
use std::net::SocketAddr;
use std::ptr::NonNull;
use std::rc::Rc;
use std::task::{Poll, Waker};
use std::time::Duration;

use core_runtime::config::{
    DebugConfig, DebugTransport, RuntimeConfig, DEFAULT_DEBUG_CONNECT_TIMEOUT,
};
use core_runtime::event_loop::{
    blocking_allowed, run_microtasks, run_until, set_suspended, with_event_loop, EventLoop,
};
use core_runtime::invocation::InvocationState;
use core_runtime::runtime::{register_before_content_hook, register_shutdown_hook, Runtime};
use cpp_builtins::ConsoleLevel;
use js::gc::handle::RootedHeap;
use js::gc::scope::{RootScope, Scope};
use platform::clock::Instant;
use serde_json::json;

use crate::connection::{Connection, Listener, LocalFuture, Received};
use crate::debugger_global;
#[cfg(not(target_arch = "wasm32"))]
use crate::native::tcp;
#[cfg(target_arch = "wasm32")]
use crate::wasm::tcp;

/// Passed to the adapter when the client of a `listen` or `connect` session closes the connection
/// without sending `disconnect`.
const DISCONNECT: &str = r#"{"type":"request","seq":0,"command":"disconnect","arguments":{}}"#;

/// Passed to the adapter when the input of a `Stdio` session ends, or its output fails, before the
/// client detached with a `disconnect` request. It terminates the debuggee.
const DISCONNECT_TERMINATE: &str =
    r#"{"type":"request","seq":0,"command":"disconnect","arguments":{"terminateDebuggee":true}}"#;

/// How long a client of a `listen` or `connect` session may take to send its first message after
/// the connection is made. A client that sends none in time is disconnected.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// How long [`Client::collect_arrived`] waits for each message. On wasm, a read of input that the
/// host already received completes only once the host has handled the read, so it takes a moment.
const ARRIVAL_WAIT: Duration = if cfg!(target_arch = "wasm32") {
    Duration::from_millis(50)
} else {
    Duration::ZERO
};

/// The error response sent to a client that connects to a `listen` session while another client
/// is attached.
const ANOTHER_CLIENT_ATTACHED: &str =
    "Another debug client is attached to this debuggee. Only one client can attach at a time.";

/// The error that ends a run after the client terminated the debuggee (see [`terminated`]).
const TERMINATED: &str = "the debug client terminated the debuggee";

/// The source of a session's clients.
pub(crate) enum Source {
    /// The process's stdin and stdout.
    Stdio,
    /// Clients that connect to a listener.
    Listen(Box<dyn Listener>),
    /// A client the runtime connects to. `timeout` is `None` for no limit.
    Connect {
        host: String,
        port: u16,
        timeout: Option<Duration>,
    },
}

pub(crate) struct Session {
    source: Source,
    client: RefCell<Option<Rc<Client>>>,
    /// Woken when a client is attached, and when the attached client detaches.
    client_waker: RefCell<Option<Waker>>,
    /// Set when a `connect` session reported running without debugging, and cleared when a client
    /// configures the session.
    undebugged_reported: Cell<bool>,
    /// Before this time, a `connect` session makes no connection attempt. Set after a failed one.
    next_connect_attempt: Cell<Option<Instant>>,
    /// Set when [`attach_client`] dispatched a message with the debugger's event loop active, and
    /// cleared by [`serve_while_running`].
    dispatched_while_attaching: Cell<bool>,
    /// The default global, for clients attached while the debuggee runs. `None` once the runtime's
    /// shutdown hook released it.
    content: RefCell<Option<RootedHeap<js::object::Object>>>,
    /// Connections of a `listen` session that arrived while a client was attached, with the time
    /// they were accepted. Each is answered with [`ANOTHER_CLIENT_ATTACHED`] and closed (see
    /// [`Session::refuse_connections`]).
    refused: RefCell<Vec<(Rc<dyn Connection>, Instant)>>,
}

/// A DAP client attached to the session.
pub(crate) struct Client {
    connection: Box<dyn Connection>,
    /// The debugger realm's global. `None` once the runtime's shutdown hook released it.
    global: RefCell<Option<RootedHeap<js::object::Object>>>,
    paused: Cell<bool>,
    resume_requested: Cell<bool>,
    configured: Cell<bool>,
    disconnected: Cell<bool>,
    /// Set once the client detached with a `disconnect` request.
    detached: Cell<bool>,
    /// Set once the client sent `initialize`.
    initialized: Cell<bool>,
    /// Messages that an interrupt took from the connection while the adapter was running, in
    /// arrival order. `None` stands for the end of the connection. They are passed to the adapter
    /// before anything else the connection delivers.
    pending: RefCell<VecDeque<Option<String>>>,
    /// When the client was attached, for [`HANDSHAKE_TIMEOUT`].
    attached_at: Instant,
    /// Set by [`Client::mark_detached`] when the detach ends the run. [`Client::dispatch`] then
    /// terminates the debuggee once the adapter returned.
    terminate_after_dispatch: Cell<bool>,
}

js::instance_local! {
    static SESSION: RefCell<Option<Rc<Session>>> = const { RefCell::new(None) };

    /// Set while a snapshot is taken with debugging enabled, so it is set in the snapshot. See
    /// [`allow_debugging_in_snapshot`].
    static DEBUGGING_ALLOWED: Cell<bool> = const { Cell::new(false) };

    /// Set while a snapshot is taken for instances that can't call `wasi:filesystem` functions.
    /// See [`allow_debugging_in_snapshot`].
    static FILESYSTEM_DISABLED: Cell<bool> = const { Cell::new(false) };

    /// Set by the first `start_after_resume` call.
    static RESUME_CHECKED: Cell<bool> = const { Cell::new(false) };

    /// Set when a session starts, and cleared by `before_export`.
    static STARTED_SINCE_EXPORT: Cell<bool> = const { Cell::new(false) };

    /// Set once `before_export` spawned the running-mode task.
    static RUNNING_TASK_SPAWNED: Cell<bool> = const { Cell::new(false) };

    /// The debugger's event loop (see [`debugger_loop`]). Registered for tracing with the runtime
    /// passed to [`debugger_loop`] until [`release`] runs.
    static DEBUGGER_LOOP: RefCell<Option<Rc<InvocationState>>> = const { RefCell::new(None) };

    /// The number of adapter calls in progress: `handleMessage`, `handleConsole`, and the
    /// adapter's `Debugger` hooks (see [`enter_adapter`]).
    static ADAPTER_DEPTH: Cell<u32> = const { Cell::new(0) };

    /// Set by [`register_for_serve`].
    static SERVING: Cell<bool> = const { Cell::new(false) };

    /// Set once [`on_interrupt`] was added to the context's interrupt callbacks.
    #[cfg(not(target_arch = "wasm32"))]
    static INTERRUPT_CALLBACK_ADDED: Cell<bool> = const { Cell::new(false) };

    /// Set when [`on_interrupt`] didn't dispatch messages because the adapter was running, and
    /// cleared when the interrupt is requested again.
    #[cfg(not(target_arch = "wasm32"))]
    static INTERRUPT_DEFERRED: Cell<bool> = const { Cell::new(false) };
}

/// The active session. The `Rc` is a clone, so no borrow of the session slot is held while the
/// adapter runs and calls host functions.
pub(crate) fn current_session() -> Option<Rc<Session>> {
    SESSION.with(|session| session.borrow().clone())
}

/// The active session's client. The `Rc` is a clone, as in [`current_session`].
pub(crate) fn current_client() -> Option<Rc<Client>> {
    current_session().and_then(|session| session.client.borrow().clone())
}

/// Start a session before the content script when `--debug` is set, and release the debugger
/// global and the debugger's event loop when the runtime is dropped. A session that fails to start
/// fails the run.
pub fn register() {
    register_before_content_hook(before_content);
    register_shutdown_hook(release);
}

/// Like [`register`], but a session that fails to start is reported on stderr, and the server runs
/// without debugging. A client that terminates the debuggee before the content script runs fails
/// the run.
pub fn register_for_serve() {
    SERVING.with(|serving| serving.set(true));
    register_before_content_hook(before_serving);
    register_shutdown_hook(release);
}

fn before_serving(runtime: &Runtime, config: &RuntimeConfig) -> Result<(), String> {
    match before_content(runtime, config) {
        Err(error) if !terminated() => {
            eprintln!("debugger: {error}. Serving without debugging.");
            Ok(())
        }
        result => result,
    }
}

/// Start a session from `--debug`. While a snapshot is taken, this only allows debugging in the
/// instances resumed from it. Fails if the session fails to start, or if the client terminated the
/// debuggee before configuring the session.
fn before_content(runtime: &Runtime, config: &RuntimeConfig) -> Result<(), String> {
    match &config.debug {
        Some(_) if config.pre_initialize => {
            allow_debugging_in_snapshot(true);
            Ok(())
        }
        Some(debug) => {
            start(runtime, debug)?;
            if terminated() {
                return Err(TERMINATED.to_string());
            }
            Ok(())
        }
        None => Ok(()),
    }
}

/// Whether the client terminated the debuggee with a `terminate` request or a `disconnect` request
/// with `terminateDebuggee`. A run that ends after that is to end successfully, without reporting
/// its error.
pub fn terminated() -> bool {
    core_runtime::event_loop::is_terminated()
}

/// Let instances resumed from the snapshot being taken start a session from `STARLING_DEBUG`
/// (see `start_after_resume`). `filesystem` is whether those instances can call
/// `wasi:filesystem` functions. If it is `false`, their sessions don't read source map files.
pub fn allow_debugging_in_snapshot(filesystem: bool) {
    DEBUGGING_ALLOWED.with(|allowed| allowed.set(true));
    FILESYSTEM_DISABLED.with(|disabled| disabled.set(!filesystem));
}

/// Whether [`allow_debugging_in_snapshot`] was called with `filesystem` set to `false` for the
/// snapshot this instance takes or was resumed from.
pub(crate) fn filesystem_disabled() -> bool {
    FILESYSTEM_DISABLED.with(Cell::get)
}

/// Start a session from the `STARLING_DEBUG` environment variable in an instance resumed from a
/// snapshot that [`allow_debugging_in_snapshot`] allowed debugging in. Does nothing after the first
/// call, without that permission, or without the variable.
///
/// The variable is read from `wasi:cli/environment`, since libc's environment is the one captured
/// in the snapshot. A value that does not parse as a `--debug` configuration, and a
/// session that fails to start, are reported on stderr, and the instance runs without a session.
#[cfg(target_arch = "wasm32")]
pub fn start_after_resume(runtime: &Runtime) {
    if RESUME_CHECKED.with(|checked| checked.replace(true)) || !DEBUGGING_ALLOWED.with(Cell::get) {
        return;
    }
    let Some((_, value)) = wasip3::cli::environment::get_environment()
        .into_iter()
        .find(|(name, _)| name == "STARLING_DEBUG")
    else {
        return;
    };
    let started = value
        .parse::<DebugConfig>()
        .map_err(|error| format!("STARLING_DEBUG is invalid: {error}"))
        .and_then(|debug| start(runtime, &debug));
    if let Err(error) = started {
        eprintln!("debugger: {error}. Running without debugging.");
    }
}

/// Prepare the debugger for an export call of a wasm instance, before the call runs any JS.
///
/// 1. In an instance resumed from a snapshot, the first call starts a session (see
///    [`start_after_resume`]).
/// 2. A `connect` session without a client connects (see [`before_request`]), unless the session
///    started since the last call. Starting a `connect` session makes the first attempt.
/// 3. Once a session exists, a task is spawned that runs for the instance's lifetime. It passes
///    the messages arriving while nothing is paused to the adapter, with the debugger's event loop
///    active, and drives that loop (see [`RunningLoop::Debugger`]).
///
/// Once the client terminated the debuggee, the instance exits with code 0. This happens in this
/// call if the client terminated it while the call attached the client, and otherwise once the
/// spawned task saw the termination.
///
/// # Safety
///
/// `raw_cx` must be valid for the instance's lifetime, with the default global's realm entered
/// whenever the spawned task is polled.
#[cfg(target_arch = "wasm32")]
pub unsafe fn before_export(runtime: &Rc<Runtime>, raw_cx: *mut js::native::RawJSContext) {
    start_after_resume(runtime);
    if !STARTED_SINCE_EXPORT.with(|started| started.replace(false)) {
        before_request(runtime);
    }
    exit_if_terminated();
    if current_session().is_none() || RUNNING_TASK_SPAWNED.with(|spawned| spawned.replace(true)) {
        return;
    }
    // The task holds the debugger's event loop, which `release` unregisters when the runtime is
    // dropped, so it holds the runtime too.
    let runtime = Rc::clone(runtime);
    platform::task::spawn_background(async move {
        // SAFETY: guaranteed by this function's caller.
        unsafe {
            serve_while_running(raw_cx, RunningLoop::Debugger, platform::clock::sleep).await;
        }
        drop(runtime);
        exit_terminated();
    });
}

/// If the client terminated the debuggee, end the session and exit the instance with code 0.
#[cfg(target_arch = "wasm32")]
pub fn exit_if_terminated() {
    if terminated() {
        exit_terminated();
    }
}

/// End the session and exit the instance with code 0, after the client terminated the debuggee.
/// The `exited` and `terminated` events were already sent by [`terminate`].
#[cfg(target_arch = "wasm32")]
fn exit_terminated() -> ! {
    finish(&Ok(()));
    platform::process::exit(0)
}

/// The debugger's event loop, created and registered with `runtime` for tracing on the first
/// call. Messages that a client sends before `configurationDone` are dispatched with it active, as
/// are running-mode messages if the running loop is [`RunningLoop::Debugger`].
pub fn debugger_loop(runtime: &Runtime) -> Rc<InvocationState> {
    DEBUGGER_LOOP.with(|slot| {
        let mut slot = slot.borrow_mut();
        let state = slot.get_or_insert_with(|| {
            let state = Rc::new(InvocationState::new());
            // SAFETY: the `Rc` keeps the state at this address, and `release` unregisters it
            // before dropping the slot's reference.
            unsafe { runtime.register_invocation(&state) };
            state
        });
        Rc::clone(state)
    })
}

/// Release the debugger global, and unregister the debugger's event loop and cancel its pending
/// futures. Runs when `runtime` is dropped, while the context is alive.
pub fn release(runtime: &Runtime) {
    #[cfg(not(target_arch = "wasm32"))]
    crate::native::threads::set_interrupt_handle(None);
    if let Some(client) = current_client() {
        client.global.borrow_mut().take();
    }
    if let Some(session) = current_session() {
        session.content.borrow_mut().take();
        session.refused.borrow_mut().clear();
    }
    if let Some(state) = DEBUGGER_LOOP.with(|slot| slot.borrow_mut().take()) {
        runtime.unregister_invocation(&state);
        state.event_loop().cancel_pending_futures();
    }
}

fn start(runtime: &Runtime, debug: &DebugConfig) -> Result<(), String> {
    #[cfg(not(target_arch = "wasm32"))]
    request_interrupts(runtime);
    let (source, connection): (_, Option<Box<dyn Connection>>) = match &debug.transport {
        DebugTransport::Stdio => {
            #[cfg(not(target_arch = "wasm32"))]
            let connection = crate::native::stdio::connect()
                .map_err(|e| format!("Starting the debugger's stdio transport failed: {e}"))?;
            #[cfg(target_arch = "wasm32")]
            let connection = crate::wasm::stdio::connect();
            (Source::Stdio, Some(Box::new(connection)))
        }
        DebugTransport::Listen { addr, port, .. } => {
            let (listener, bound) = tcp::listen(*addr, *port).map_err(|e| {
                let addr = SocketAddr::from((*addr, *port));
                format!("Binding the debug listener to {addr} failed: {e}")
            })?;
            eprintln!("debugger listening on {bound}");
            (Source::Listen(Box::new(listener)), None)
        }
        DebugTransport::Connect {
            host,
            port,
            timeout,
        } => (
            Source::Connect {
                host: host.clone(),
                port: *port,
                timeout: *timeout,
            },
            None,
        ),
    };
    let session = Rc::new(Session {
        source,
        client: RefCell::new(None),
        client_waker: RefCell::new(None),
        undebugged_reported: Cell::new(false),
        next_connect_attempt: Cell::new(None),
        dispatched_while_attaching: Cell::new(false),
        content: RefCell::new(Some(RootedHeap::new(runtime.default_global().global()))),
        refused: RefCell::new(Vec::new()),
    });
    SESSION.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&session)));
    platform::process::set_exit_hook(finish_on_exit);
    STARTED_SINCE_EXPORT.with(|started| started.set(true));
    debugger_loop(runtime);
    let wait = matches!(debug.transport, DebugTransport::Listen { wait: true, .. });
    let attached = if wait {
        session.attach_configured_client(runtime)
    } else {
        match connection.or_else(|| session.connect()) {
            Some(connection) => session.attach_waiting(runtime, connection),
            None => Ok(()),
        }
    };
    if let Err(error) = attached {
        // A start that fails leaves no session behind.
        let session = SESSION.with(|slot| slot.borrow_mut().take());
        drop(session);
        return Err(error);
    }
    Ok(())
}

/// Connect to the client of a `connect` session that has none, and attach it, blocking until the
/// client has configured the session or disconnected. Does nothing for other sessions, while a
/// client is attached, and after the client terminated the debuggee. After a failed connection
/// attempt, no attempt is made until the attempt's timeout has elapsed again (see
/// [`Session::connect`]).
///
/// First, the client of a `listen` or `connect` session is released if its connection ended or
/// it detached.
///
/// On wasm, connecting and waiting block the instance in `block_on`.
pub fn before_request(runtime: &Runtime) {
    let Some(session) = current_session() else {
        return;
    };
    if terminated() {
        return;
    }
    session.release_disconnected_client();
    if session.client.borrow().is_some() {
        return;
    }
    if let Some(connection) = session.connect() {
        if let Err(error) = session.attach_waiting(runtime, connection) {
            eprintln!("debugger: {error}");
        }
    }
}

impl Session {
    /// Returns a connection to the client of a `connect` session, or `None` for other sessions and
    /// when no connection was made. A failed attempt is reported with
    /// [`Session::report_undebugged`]. After a failed attempt, calls make no attempt until the
    /// session's timeout has elapsed, or [`DEFAULT_DEBUG_CONNECT_TIMEOUT`] if it has no timeout.
    fn connect(&self) -> Option<Box<dyn Connection>> {
        let Source::Connect {
            host,
            port,
            timeout,
        } = &self.source
        else {
            return None;
        };
        if self
            .next_connect_attempt
            .get()
            .is_some_and(|next| Instant::now() < next)
        {
            return None;
        }
        match tcp::connect(host, *port, *timeout) {
            Ok(connection) => {
                self.next_connect_attempt.set(None);
                Some(Box::new(connection))
            }
            Err(error) => {
                let delay = timeout.unwrap_or(DEFAULT_DEBUG_CONNECT_TIMEOUT);
                self.next_connect_attempt.set(Some(Instant::now() + delay));
                self.report_undebugged(&format!("no client at {host}:{port} ({error})"));
                None
            }
        }
    }

    /// Accept clients on a `listen` session's listener and attach them with
    /// [`Session::attach_waiting`] until one configures the session or terminates the debuggee. A
    /// client that disconnects or detaches before configuring the session is released, which is
    /// reported on stderr, and the next client is accepted.
    fn attach_configured_client(&self, runtime: &Runtime) -> Result<(), String> {
        let Source::Listen(listener) = &self.source else {
            return Ok(());
        };
        loop {
            let connection = listener
                .accept_blocking()
                .ok_or("Accepting a debug client failed")?;
            self.attach_waiting(runtime, connection)?;
            let left = current_client()
                .is_none_or(|client| client.disconnected.get() || client.detached.get());
            if terminated() || !left {
                return Ok(());
            }
            self.release_disconnected_client();
            eprintln!(
                "debugger: the client disconnected before configuring the session, waiting for \
                 another client"
            );
        }
    }

    /// Attach `connection` with [`attach_client`], waiting with the debugger's event loop, and
    /// record whether the client configured the session with [`Session::check_configured`].
    fn attach_waiting(
        &self,
        runtime: &Runtime,
        connection: Box<dyn Connection>,
    ) -> Result<(), String> {
        let debugger_loop = debugger_loop(runtime);
        let client = attach_client(
            &runtime.default_global(),
            connection,
            Some(debugger_loop.event_loop()),
        )?;
        self.check_configured(&client);
        Ok(())
    }

    /// For a `connect` session, record whether `client`, attached with `wait`, configured the
    /// session. A client that disconnected or detached before configuring it is reported with
    /// [`Session::report_undebugged`]. Does nothing for other sessions.
    ///
    /// Note: the adapter also marks the session configured when the client disconnects or
    /// detaches, so `configured` alone does not tell the cases apart.
    fn check_configured(&self, client: &Client) {
        let Source::Connect { host, port, .. } = &self.source else {
            return;
        };
        if !client.disconnected.get() && !client.detached.get() {
            self.undebugged_reported.set(false);
        } else {
            self.report_undebugged(&format!(
                "the client at {host}:{port} disconnected before configuring the session"
            ));
        }
    }

    /// Print that a `connect` session runs without debugging because of `reason`, unless that was
    /// already reported and no client configured the session since.
    fn report_undebugged(&self, reason: &str) {
        if !self.undebugged_reported.replace(true) {
            eprintln!("debugger: {reason}, running without debugging");
        }
    }

    /// Resolves once the session has a client whose connection has not ended, or the client
    /// terminated the debuggee.
    async fn connected_client(&self) {
        std::future::poll_fn(|cx| {
            let connected = self
                .client
                .borrow()
                .as_ref()
                .is_some_and(|client| !client.disconnected.get());
            if connected || terminated() {
                return Poll::Ready(());
            }
            *self.client_waker.borrow_mut() = Some(cx.waker().clone());
            Poll::Pending
        })
        .await
    }

    /// Resolves once [`Session::release_disconnected_client`] would release `client`, the client
    /// terminated the debuggee, `client` has pending messages, or [`Connection::try_recv`] would
    /// return something other than `Empty` for its connection.
    async fn client_ready(&self, client: &Client) {
        let mut ready = client.connection.ready();
        std::future::poll_fn(|cx| {
            if self.releases(client) || terminated() || !client.pending.borrow().is_empty() {
                return Poll::Ready(());
            }
            *self.client_waker.borrow_mut() = Some(cx.waker().clone());
            ready.as_mut().poll(cx)
        })
        .await
    }

    /// Whether [`Session::release_disconnected_client`] releases `client`: its connection ended or
    /// it detached, and the session is not a `Stdio` session.
    fn releases(&self, client: &Client) -> bool {
        !matches!(self.source, Source::Stdio)
            && (client.disconnected.get() || client.detached.get())
    }

    fn wake_client_waker(&self) {
        if let Some(waker) = self.client_waker.borrow_mut().take() {
            waker.wake();
        }
    }

    /// Attach a client that connected to a `listen` session's listener, with the default global
    /// as the content global. Does nothing for other sessions, and without such a client.
    ///
    /// # Safety
    ///
    /// `raw_cx` must be valid, with a realm entered.
    #[cfg(not(target_arch = "wasm32"))]
    unsafe fn attach_arrived_client(&self, raw_cx: *mut js::native::RawJSContext) {
        let Source::Listen(listener) = &self.source else {
            return;
        };
        let Some(content) = self
            .content
            .borrow()
            .as_ref()
            // SAFETY: `self.content` roots the global until `release` takes it.
            .and_then(|global| NonNull::new(unsafe { global.as_ptr() }))
        else {
            return;
        };
        let Some(connection) = listener.try_accept() else {
            return;
        };
        // SAFETY: guaranteed by this function's caller.
        let current = unsafe { RootScope::from_current_realm(raw_cx) };
        let scope = RootScope::new_with_realm(current.cx_mut(), content);
        if let Err(error) = attach_client(&scope, connection, None) {
            eprintln!("debugger: {error}");
        }
    }

    /// Answer every request of the connections in `refused` with [`ANOTHER_CLIENT_ATTACHED`] and
    /// close them. A connection that closed, and one that sent no message within
    /// [`HANDSHAKE_TIMEOUT`], is closed without an answer. Returns when the next one times out, or
    /// `None` if none is left.
    fn refuse_connections(&self) -> Option<Instant> {
        let mut refused = self.refused.borrow_mut();
        refused.retain(|(connection, accepted)| {
            let request = match connection.try_recv() {
                Received::Empty
                    if Instant::now().saturating_duration_since(*accepted) < HANDSHAKE_TIMEOUT =>
                {
                    return true
                }
                Received::Message(message) => Some(message),
                Received::Empty | Received::Closed => None,
            };
            if let Some(request) = request.and_then(|message| {
                serde_json::from_str::<serde_json::Value>(&message)
                    .ok()
                    .filter(|request| request["type"] == "request")
            }) {
                connection.send(error_response(&request, ANOTHER_CLIENT_ATTACHED));
            }
            connection.close(Vec::new());
            false
        });
        refused
            .iter()
            .map(|(_, accepted)| *accepted + HANDSHAKE_TIMEOUT)
            .min()
    }

    /// Close and drop the client once its connection ended or it detached, and stop forwarding
    /// output to it (see [`forward_output`]). Messages queued before are written before the
    /// connection closes. A `Stdio` session keeps its client until [`finish`].
    fn release_disconnected_client(&self) {
        let client = self
            .client
            .borrow_mut()
            .take_if(|client| self.releases(client));
        if let Some(client) = client {
            forward_output(false);
            client.connection.close(Vec::new());
        }
    }
}

/// Create a debugger realm for `connection`, make it the session's client, and evaluate the
/// adapter in it. If `wait` is `Some`, this returns once the client has configured the session,
/// disconnected or terminated the debuggee, and the connection was flushed with
/// [`Connection::flush`]. Messages that arrive meanwhile are dispatched with that loop active, and
/// microtasks are drained after each. The loop is not driven, and every event loop is suspended
/// while this waits. On error, the session has no client.
///
/// The client of a `listen` or `connect` session that sends no message within
/// [`HANDSHAKE_TIMEOUT`] is disconnected, which is reported on stderr.
///
/// `content` must have the default global's realm entered. The adapter receives that global as
/// `contentGlobal`.
pub(crate) fn attach_client(
    content: &Scope<'_>,
    connection: Box<dyn Connection>,
    wait: Option<&EventLoop>,
) -> Result<Rc<Client>, String> {
    let Some(session) = current_session() else {
        return Err("Attaching a debug client failed: no debug session is active".to_string());
    };
    // The debugger realm stays entered only while the adapter is evaluated.
    let client = {
        let scope = debugger_global::create(content)?;
        let client = Rc::new(Client {
            connection,
            global: RefCell::new(Some(RootedHeap::new(scope.global()))),
            paused: Cell::new(false),
            resume_requested: Cell::new(false),
            configured: Cell::new(false),
            disconnected: Cell::new(false),
            detached: Cell::new(false),
            initialized: Cell::new(false),
            pending: RefCell::new(VecDeque::new()),
            attached_at: Instant::now(),
            terminate_after_dispatch: Cell::new(false),
        });
        *session.client.borrow_mut() = Some(Rc::clone(&client));
        session.wake_client_waker();

        // Messages that arrive while the adapter is evaluated wait until it defined
        // `handleMessage`.
        enter_adapter();
        let evaluated = debugger_global::evaluate_adapter(&scope);
        leave_adapter();
        if let Err(error) = evaluated {
            session.client.borrow_mut().take();
            return Err(error);
        }
        client
    };
    if let Some(event_loop) = wait {
        // SAFETY: the pointer is only passed to `in_debugger_realm`, which roots what it uses.
        let raw_cx = unsafe { content.raw_cx_no_gc() };
        let handshake = !matches!(session.source, Source::Stdio);
        set_suspended(true);
        while !client.configured.get()
            && !client.disconnected.get()
            && !terminated()
            && client.global_ptr().is_some()
        {
            // SAFETY: `raw_cx` is valid, with the content realm entered.
            unsafe {
                client.in_debugger_realm(raw_cx, event_loop, true, |client, scope| {
                    if handshake && !client.initialized.get() {
                        client.receive_first(scope);
                    } else {
                        client.receive_blocking(scope);
                    }
                });
            }
            session.dispatched_while_attaching.set(true);
        }
        set_suspended(false);
        client.connection.flush();
    }
    Ok(client)
}

/// The event loop that is active while messages that arrive in running mode are dispatched.
pub enum RunningLoop<'a> {
    /// The content invocation's loop, which the content driver drives (command modes).
    Content(&'a EventLoop),
    /// The debugger's event loop, which `serve_while_running` drives (serve modes).
    Debugger,
}

/// Pass messages that arrive while the debuggee runs to the adapter, attach clients that connect
/// to a `listen` session's listener while no client is attached, and drive a
/// [`RunningLoop::Debugger`] loop with [`run_until`] and `sleep`. Completes only once the client
/// terminated the debuggee (see [`terminated`]).
///
/// Without a client and a listener, this waits until a client is attached elsewhere, such as by
/// [`before_request`] in a `connect` session. If `running` is [`RunningLoop::Debugger`] and no
/// session started before the first poll, this does nothing.
///
/// A [`RunningLoop::Debugger`] loop is driven while it is alive. Once [`run_until`] returned, the
/// loop is driven again only after a message was dispatched with it active, here or by
/// [`attach_client`], since [`run_until`] returns after one step for a loop whose stop was
/// requested.
///
/// The adapter runs with `running`'s loop active, so content code called by an `evaluate` can use
/// it. Microtasks are drained after each message, since `EventLoop::step` requires an empty queue.
///
/// # Safety
///
/// `raw_cx` must be valid for the lifetime of the future, with the default global's realm entered
/// whenever the future is polled.
pub async unsafe fn serve_while_running<S, F>(
    raw_cx: *mut js::native::RawJSContext,
    running: RunningLoop<'_>,
    sleep: S,
) where
    S: Fn(Duration) -> F,
    F: Future<Output = ()>,
{
    let debugger_loop = matches!(running, RunningLoop::Debugger)
        .then(|| DEBUGGER_LOOP.with(|slot| slot.borrow().clone()))
        .flatten();
    let (event_loop, drive) = match (running, &debugger_loop) {
        (RunningLoop::Content(event_loop), _) => (event_loop, false),
        (RunningLoop::Debugger, Some(state)) => (state.event_loop(), true),
        (RunningLoop::Debugger, None) => return std::future::pending().await,
    };
    // The `run_until` future driving a `Debugger` loop. `None` until the loop is alive, and
    // again once `run_until` returned.
    let mut driving: Option<LocalFuture<'_>> = None;
    // Whether a message was dispatched since `run_until` last returned.
    let mut dispatched = true;
    loop {
        if let Some(client) = current_client() {
            // SAFETY: guaranteed by this function's caller.
            dispatched |= unsafe { client.dispatch_received(raw_cx, event_loop, true) };
        }
        if terminated() {
            return;
        }
        let session = current_session();
        if let Some(session) = &session {
            dispatched |= session.dispatched_while_attaching.take();
        }
        if let Some(client) = current_client() {
            // SAFETY: guaranteed by this function's caller.
            unsafe { client.end_silent_handshake(raw_cx, event_loop) };
        }
        let session_listener = session.as_deref().and_then(|session| {
            session.release_disconnected_client();
            match &session.source {
                Source::Listen(listener) => Some((session, listener)),
                _ => None,
            }
        });
        let attached = session
            .as_deref()
            .is_some_and(|session| session.client.borrow().is_some());
        if let Some((session, listener)) = session_listener {
            if let Some(connection) = listener.try_accept() {
                if attached {
                    eprintln!("debugger: refused a client while another client is attached");
                    session
                        .refused
                        .borrow_mut()
                        .push((Rc::from(connection), Instant::now()));
                } else {
                    // SAFETY: guaranteed by this function's caller.
                    let content = unsafe { RootScope::from_current_realm(raw_cx) };
                    if let Err(error) = attach_client(&content, connection, None) {
                        eprintln!("debugger: {error}");
                    }
                }
                continue;
            }
        }
        let listener = session_listener.map(|(_, listener)| listener);
        // The next time something here has to happen without a message or a connection: a
        // refused connection or a client's handshake times out.
        let deadline = [
            session.as_deref().and_then(Session::refuse_connections),
            current_client().and_then(|client| client.handshake_deadline()),
        ]
        .into_iter()
        .flatten()
        .min();
        if drive && driving.is_none() && dispatched && event_loop.is_alive() {
            // SAFETY: guaranteed by this function's caller.
            driving = Some(Box::pin(unsafe {
                run_until(raw_cx, event_loop, &sleep, |_| false)
            }));
        }
        let client = current_client().filter(|client| !client.disconnected.get());
        let refused: Vec<Rc<dyn Connection>> = session
            .as_deref()
            .map(|session| {
                let refused = session.refused.borrow();
                refused
                    .iter()
                    .map(|(connection, _)| Rc::clone(connection))
                    .collect()
            })
            .unwrap_or_default();
        let mut waiting: Vec<LocalFuture<'_>> = vec![match (&client, listener, &session) {
            (Some(client), _, Some(session)) => Box::pin(session.client_ready(client)),
            (None, Some(listener), _) => listener.ready(),
            (None, None, Some(session)) => Box::pin(session.connected_client()),
            (_, _, None) => Box::pin(std::future::pending()),
        }];
        if let (Some(_), Some(listener)) = (&client, listener) {
            waiting.push(listener.ready());
        }
        for connection in &refused {
            waiting.push(connection.ready());
        }
        if let Some(deadline) = deadline {
            waiting.push(Box::pin(sleep(
                deadline.saturating_duration_since(Instant::now()),
            )));
        }
        let mut ready: LocalFuture<'_> = Box::pin(std::future::poll_fn(move |cx| {
            if waiting
                .iter_mut()
                .any(|future| future.as_mut().poll(cx).is_ready())
            {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        }));
        match &mut driving {
            None => ready.await,
            Some(run) => {
                let returned = std::future::poll_fn(|cx| {
                    if ready.as_mut().poll(cx).is_ready() {
                        return Poll::Ready(false);
                    }
                    run.as_mut().poll(cx).map(|()| true)
                })
                .await;
                if returned {
                    driving = None;
                    dispatched = false;
                }
            }
        }
    }
}

/// Pass the messages that have arrived from the client to the adapter, with `event_loop` active,
/// without waiting for more. A run calls this once its content code finished, so requests that
/// arrived while the last of that code ran are answered before the session ends.
///
/// # Safety
///
/// `raw_cx` must be valid, with a realm entered.
pub unsafe fn dispatch_arrived(raw_cx: *mut js::native::RawJSContext, event_loop: &EventLoop) {
    if let Some(client) = current_client() {
        client.collect_arrived();
        // SAFETY: guaranteed by this function's caller.
        unsafe { client.dispatch_received(raw_cx, event_loop, true) };
    }
}

impl Client {
    /// Pass every message that has arrived to the adapter, with the debugger realm entered and
    /// `event_loop` active, and drain microtasks after each if `drain` is set. A closed connection
    /// passes [`DISCONNECT`] instead, once. Stops once the client terminated the debuggee. Returns
    /// whether anything was passed.
    ///
    /// # Safety
    ///
    /// `raw_cx` must be valid, with a realm entered.
    unsafe fn dispatch_received(
        &self,
        raw_cx: *mut js::native::RawJSContext,
        event_loop: &EventLoop,
        drain: bool,
    ) -> bool {
        let mut dispatched = false;
        while !self.disconnected.get() && !terminated() {
            let message = match self.next_received() {
                Received::Empty => break,
                Received::Message(message) => Some(message),
                Received::Closed => None,
            };
            // SAFETY: guaranteed by this function's caller.
            unsafe {
                self.in_debugger_realm(raw_cx, event_loop, drain, |client, scope| match message {
                    Some(message) => client.receive(scope, message),
                    None => client.disconnect(scope),
                });
            }
            dispatched = true;
        }
        dispatched
    }

    /// Run `f` with the debugger realm entered and `event_loop` active, then drain microtasks if
    /// `drain` is set. Does nothing once the debugger global is released.
    ///
    /// # Safety
    ///
    /// `raw_cx` must be valid, with a realm entered.
    unsafe fn in_debugger_realm(
        &self,
        raw_cx: *mut js::native::RawJSContext,
        event_loop: &EventLoop,
        drain: bool,
        f: impl FnOnce(&Client, &Scope<'_>),
    ) {
        // SAFETY: guaranteed by this function's caller.
        let content = unsafe { RootScope::from_current_realm(raw_cx) };
        let Some(global) = self.global_ptr() else {
            return;
        };
        with_event_loop(event_loop, |_| {
            {
                let scope = RootScope::new_with_realm(content.cx_mut(), global);
                f(self, &scope);
            }
            if drain {
                run_microtasks(&content);
            }
        });
    }

    /// Pass a console message to the adapter's `handleConsole`, which sends it as an `output` event
    /// with `category`, `output` and `group`, located at the position of the newest debuggee
    /// frame. If `group` is empty, the event neither starts nor ends a group. `handleConsole` runs
    /// between [`enter_adapter`] and [`leave_adapter`]. Returns `false` if the debugger global is
    /// released or `handleConsole` threw, which clears the exception. Returns `true` if the client
    /// terminated the debuggee during the call.
    ///
    /// # Safety
    ///
    /// `raw_cx` must be valid, with a realm entered.
    unsafe fn located_output(
        &self,
        raw_cx: *mut js::native::RawJSContext,
        category: &str,
        output: &str,
        group: &str,
    ) -> bool {
        // SAFETY: guaranteed by this function's caller.
        let content = unsafe { RootScope::from_current_realm(raw_cx) };
        let Some(global) = self.global_ptr() else {
            return false;
        };
        let scope = RootScope::new_with_realm(content.cx_mut(), global);
        enter_adapter();
        let called = js::Function::call_by_name(
            &scope,
            scope.global().handle(),
            c"handleConsole",
            &[category, output, group],
        );
        leave_adapter();
        if called.is_err() && !terminated() {
            js::error::ExnThrown::capture(&scope);
            return false;
        }
        true
    }

    /// The debugger global's address, or `None` once the runtime's shutdown hook released it.
    fn global_ptr(&self) -> Option<NonNull<js::native::JSObject>> {
        let global = self.global.borrow();
        // SAFETY: `self.global` roots the object while `self` is alive, until `release` takes it.
        // `release` runs only when the runtime is dropped, so it doesn't run while
        // `in_debugger_realm` uses the pointer.
        global
            .as_ref()
            .and_then(|global| NonNull::new(unsafe { global.as_ptr() }))
    }

    pub(crate) fn send(&self, body: String) {
        self.connection.send(body);
    }

    pub(crate) fn mark_configured(&self) {
        self.configured.set(true);
    }

    /// Record that the client detached with a `disconnect` request. A client of a `Stdio` session
    /// that serves requests can't attach again, so the debuggee is then terminated once the
    /// adapter has answered the request.
    pub(crate) fn mark_detached(&self) {
        self.detached.set(true);
        stop_forwarding_output();
        if let Some(session) = current_session() {
            if matches!(session.source, Source::Stdio) && SERVING.with(Cell::get) {
                self.terminate_after_dispatch.set(true);
            }
            session.wake_client_waker();
        }
    }

    pub(crate) fn request_resume(&self) {
        self.resume_requested.set(true);
    }

    /// Whether [`pause`] would block: blocking is allowed, and the client is connected and not
    /// already paused.
    fn may_pause(&self) -> bool {
        !self.paused.get() && !self.disconnected.get() && blocking_allowed()
    }

    /// Move every message that the connection can deliver without waiting to `pending`. On wasm,
    /// this reads input that arrived while nothing read the connection, such as while the
    /// debuggee ran without yielding.
    fn collect_arrived(&self) {
        let mut pending = self.pending.borrow_mut();
        while pending.back().is_none_or(Option::is_some) {
            match self.connection.recv_timeout(ARRIVAL_WAIT) {
                Received::Message(message) => pending.push_back(Some(message)),
                Received::Closed => pending.push_back(None),
                Received::Empty => break,
            }
        }
    }

    /// The next pending message (see `pending`), or the next message the connection delivers
    /// without blocking.
    fn next_received(&self) -> Received {
        match self.pending.borrow_mut().pop_front() {
            Some(Some(message)) => Received::Message(message),
            Some(None) => Received::Closed,
            None => self.connection.try_recv(),
        }
    }

    /// Move the messages that have arrived on the connection to `pending`. Returns whether a
    /// message in `pending` interrupts debuggee code that the adapter runs: a `pause`,
    /// `terminate` or `disconnect` request, or the end of the connection.
    #[cfg(not(target_arch = "wasm32"))]
    fn take_arrived(&self) -> bool {
        let mut pending = self.pending.borrow_mut();
        if pending.back().is_none_or(Option::is_some) {
            loop {
                match self.connection.try_recv() {
                    Received::Message(message) => pending.push_back(Some(message)),
                    Received::Closed => {
                        pending.push_back(None);
                        break;
                    }
                    Received::Empty => break,
                }
            }
        }
        pending.iter().any(|message| match message {
            None => true,
            Some(message) => {
                serde_json::from_str::<serde_json::Value>(message).is_ok_and(|message| {
                    message["type"] == "request"
                        && matches!(
                            message["command"].as_str(),
                            Some("pause" | "terminate" | "disconnect")
                        )
                })
            }
        })
    }

    /// Wait for the next message and pass it to the adapter. A closed connection passes
    /// [`DISCONNECT`] or [`DISCONNECT_TERMINATE`] instead, once (see [`Client::disconnect`]).
    ///
    /// `scope` must have the debugger realm entered.
    fn receive_blocking(&self, scope: &Scope<'_>) {
        let message = match self.pending.borrow_mut().pop_front() {
            Some(message) => message,
            None => self.connection.recv_blocking(),
        };
        match message {
            Some(message) => self.receive(scope, message),
            None => self.disconnect(scope),
        }
    }

    /// Like [`Client::receive_blocking`], but if no message arrives before the client's
    /// [`HANDSHAKE_TIMEOUT`] has elapsed, report that on stderr and disconnect the client.
    ///
    /// `scope` must have the debugger realm entered.
    fn receive_first(&self, scope: &Scope<'_>) {
        if !self.pending.borrow().is_empty() {
            self.receive_blocking(scope);
            return;
        }
        let remaining = HANDSHAKE_TIMEOUT
            .saturating_sub(Instant::now().saturating_duration_since(self.attached_at));
        match self.connection.recv_timeout(remaining) {
            Received::Message(message) => self.receive(scope, message),
            Received::Closed => self.disconnect(scope),
            Received::Empty => {
                report_silent_client();
                self.disconnect(scope);
            }
        }
    }

    /// When the client's [`HANDSHAKE_TIMEOUT`] ends, or `None` once it sent a message or
    /// disconnected, and for a `Stdio` session.
    fn handshake_deadline(&self) -> Option<Instant> {
        let stdio =
            current_session().is_some_and(|session| matches!(session.source, Source::Stdio));
        (!stdio && !self.initialized.get() && !self.disconnected.get())
            .then(|| self.attached_at + HANDSHAKE_TIMEOUT)
    }

    /// Disconnect the client, as [`Client::receive_first`] does, if its handshake deadline (see
    /// [`Client::handshake_deadline`]) has passed.
    ///
    /// # Safety
    ///
    /// `raw_cx` must be valid, with a realm entered.
    unsafe fn end_silent_handshake(
        &self,
        raw_cx: *mut js::native::RawJSContext,
        event_loop: &EventLoop,
    ) {
        if self
            .handshake_deadline()
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            report_silent_client();
            // SAFETY: guaranteed by this function's caller.
            unsafe {
                self.in_debugger_realm(raw_cx, event_loop, true, |client, scope| {
                    client.disconnect(scope)
                });
            }
        }
    }

    /// Pass `message`, which the client sent, to the adapter. Until the client sent `initialize`,
    /// every other request gets an error response instead, and other messages are dropped.
    ///
    /// `scope` must have the debugger realm entered.
    fn receive(&self, scope: &Scope<'_>, message: String) {
        if !self.initialized.get() {
            let request = serde_json::from_str::<serde_json::Value>(&message).unwrap_or_default();
            if request["type"] != "request" {
                return;
            }
            if request["command"] != "initialize" {
                self.send(error_response(
                    &request,
                    "The first request must be `initialize`",
                ));
                return;
            }
            self.initialized.set(true);
            forward_output(true);
        }
        self.dispatch(scope, message);
    }

    /// Pass the end of the connection to the adapter, once: [`DISCONNECT_TERMINATE`] for a
    /// `Stdio` session whose client hasn't detached, which terminates the debuggee, and
    /// [`DISCONNECT`] otherwise, which detaches the client.
    fn disconnect(&self, scope: &Scope<'_>) {
        if !self.disconnected.replace(true) {
            stop_forwarding_output();
            let stdio =
                current_session().is_some_and(|session| matches!(session.source, Source::Stdio));
            let message = if stdio && !self.detached.get() {
                DISCONNECT_TERMINATE
            } else {
                DISCONNECT
            };
            self.dispatch(scope, message.to_string());
        }
    }

    /// Call the adapter's `handleMessage` with `message`. An exception it throws becomes an
    /// `important` output event, unless the client terminated the debuggee.
    ///
    /// `scope` must have the debugger realm entered.
    fn dispatch(&self, scope: &Scope<'_>, message: String) {
        enter_adapter();
        let called = js::Function::call_by_name(
            scope,
            scope.global().handle(),
            c"handleMessage",
            &[message],
        );
        leave_adapter();
        if called.is_err() && !terminated() {
            let error = js::error::ExnThrown::capture(scope);
            self.send(output_event(
                "important",
                &format!("Debug adapter error: {error}\n"),
            ));
        }
        if self.terminate_after_dispatch.take() && !terminated() {
            terminate();
        }
    }

    /// End the session: answer the requests that arrived and weren't passed to the adapter, send
    /// `error` as output, then `exited` with `exit_code` and `terminated`, and close the connection
    /// once they are written. A `terminate` or `disconnect` request is answered with success, and any
    /// other request with an error saying that the debuggee exited.
    fn end(&self, error: Option<&str>, exit_code: i32) {
        forward_output(false);
        let mut last = Vec::with_capacity(3);
        self.collect_arrived();
        while let Received::Message(message) = self.next_received() {
            let Ok(request) = serde_json::from_str::<serde_json::Value>(&message) else {
                continue;
            };
            if request["type"] != "request" {
                continue;
            }
            last.push(match request["command"].as_str() {
                Some("terminate" | "disconnect") => json!({
                    "type": "response",
                    "request_seq": request["seq"],
                    "command": request["command"],
                    "success": true,
                })
                .to_string(),
                _ => error_response(&request, "The debuggee exited"),
            });
        }
        if let Some(message) = error {
            last.push(output_event("stderr", &format!("{message}\n")));
        }
        last.push(
            json!({ "type": "event", "event": "exited", "body": { "exitCode": exit_code } })
                .to_string(),
        );
        last.push(json!({ "type": "event", "event": "terminated" }).to_string());
        self.connection.close(last);
    }
}

/// Block in the adapter's hook, passing messages to it, until it calls `resume`, the client
/// disconnects or the client terminates the debuggee, and then flush the connection with
/// [`Connection::flush`]. Returns without blocking if [`may_pause`] is `false`. Every event loop
/// is suspended while this blocks. On wasm, this blocks the instance in `block_on`, which
/// suspends every other request in flight on the instance until it returns.
///
/// After the client terminated the debuggee, this fails with [`js::context::Terminate`], which
/// ends the hook and the paused debuggee code uncatchably.
///
/// Microtasks queued while this blocks, such as the reactions of a promise settled by an
/// `evaluate`, are held until the next microtask drain after the hook returns (see
/// [`js::jobs::hold_jobs_queued_during`]).
///
/// `scope` must have the debugger realm entered, which holds for host functions called by the
/// adapter.
pub(crate) fn pause(scope: &Scope<'_>) -> Result<(), js::context::Terminate> {
    let Some(client) = current_client() else {
        return Ok(());
    };
    if !client.may_pause() {
        return Ok(());
    }
    // A resume dispatched after the adapter announced the stop, but before this call, ends this
    // pause. So we reset the flag when the pause ends.
    client.paused.set(true);
    set_suspended(true);
    js::jobs::hold_jobs_queued_during(scope, || {
        while !client.resume_requested.get() && !client.disconnected.get() && !terminated() {
            client.receive_blocking(scope);
        }
    });
    client.resume_requested.set(false);
    client.connection.flush();
    set_suspended(false);
    client.paused.set(false);
    if terminated() {
        js::jobs::clear_held_jobs();
        return Err(js::context::Terminate);
    }
    Ok(())
}

/// Whether [`pause`] would block: blocking is allowed, and a client is attached, connected, and
/// not already paused.
pub(crate) fn may_pause() -> bool {
    current_client().is_some_and(|client| client.may_pause())
}

/// Record that the client terminated the debuggee (see [`terminated`]), end its connection as if
/// the process exited successfully, and stop every event loop with
/// [`core_runtime::event_loop::terminate`]. Held microtasks are dropped.
///
/// The runtime then unwinds. A paused hook fails uncatchably (see [`pause`]). On native targets,
/// an interrupt is requested, and [`on_interrupt`] ends all code that runs afterwards.
/// [`serve_while_running`] completes, and a client that is still attaching stops waiting.
pub(crate) fn terminate() {
    core_runtime::event_loop::terminate();
    js::jobs::clear_held_jobs();
    #[cfg(not(target_arch = "wasm32"))]
    crate::native::threads::request_interrupt();
    let Some(session) = current_session() else {
        return;
    };
    let client = session.client.borrow_mut().take();
    if let Some(client) = client {
        client.end(None, 0);
    }
    session.wake_client_waker();
}

/// End the session: send `result`'s error as output, then `exited` and `terminated`, and wait
/// until they are written. `exited` reports exit code 1 for an error and 0 otherwise. Does nothing
/// without a session.
pub fn finish(result: &Result<(), String>) {
    end_session(
        result.as_ref().err().map(String::as_str),
        i32::from(result.is_err()),
    );
}

/// The exit hook a session sets: end the session with the code the process exits with.
fn finish_on_exit(code: u8) {
    end_session(None, code.into());
}

/// End the session: send `error` as output, then `exited` with `exit_code` and `terminated`, and
/// wait until they are written. Does nothing without a session.
fn end_session(error: Option<&str>, exit_code: i32) {
    #[cfg(not(target_arch = "wasm32"))]
    crate::native::threads::set_interrupt_handle(None);
    let Some(session) = SESSION.with(|slot| slot.borrow_mut().take()) else {
        return;
    };
    let client = session.client.borrow_mut().take();
    if let Some(client) = client {
        client.end(error, exit_code);
    }
}

/// End the run's session with [`finish`]. If no session started and `debug` is the `stdio`
/// transport, a failed `result` is reported to the client that started the process instead: the
/// first request it sends within [`HANDSHAKE_TIMEOUT`] gets a failed response with the error as
/// its message. Natively, nothing is read if stdin is a terminal.
pub fn finish_run(debug: &DebugConfig, result: &Result<(), String>) {
    if current_session().is_some() {
        finish(result);
        return;
    }
    let (Err(error), DebugTransport::Stdio) = (result, &debug.transport) else {
        return;
    };
    #[cfg(not(target_arch = "wasm32"))]
    let connection = {
        // SAFETY: `isatty` has no precondition.
        if unsafe { libc::isatty(0) } == 1 {
            return;
        }
        match crate::native::stdio::connect_uncaptured() {
            Ok(connection) => connection,
            Err(_) => return,
        }
    };
    #[cfg(target_arch = "wasm32")]
    let connection = crate::wasm::stdio::connect();
    if let Received::Message(message) = connection.recv_timeout(HANDSHAKE_TIMEOUT) {
        if let Ok(request) = serde_json::from_str::<serde_json::Value>(&message) {
            if request["type"] == "request" {
                connection.send(error_response(&request, error));
            }
        }
    }
    connection.close(Vec::new());
}

/// An `output` event body with `output` as its text.
pub(crate) fn output_event(category: &str, output: &str) -> String {
    json!({
        "type": "event",
        "event": "output",
        "body": { "category": category, "output": output },
    })
    .to_string()
}

/// Forward console messages and reports of uncaught errors to the client as `output` events. If
/// `forward` is `false`, write them to stdout and stderr again.
fn forward_output(forward: bool) {
    if forward {
        cpp_builtins::set_console_sink(Some(console_sink));
        js::exception::set_report_sink(Some(diagnostics_sink));
    } else {
        cpp_builtins::set_console_sink(None);
        js::exception::set_report_sink(None);
    }
}

/// Write console messages and reports of uncaught errors to stdout and stderr again, for a client
/// that disconnected or detached. A `Stdio` session keeps forwarding them to its client until
/// [`finish`].
fn stop_forwarding_output() {
    if current_session().is_some_and(|session| !matches!(session.source, Source::Stdio)) {
        forward_output(false);
    }
}

/// Forwards reports of uncaught errors as `stderr` output events while a connected client is
/// attached, and writes them to stderr otherwise.
fn diagnostics_sink(message: &str) {
    match current_client().filter(|client| !client.disconnected.get()) {
        Some(client) => client.send(output_event("stderr", &format!("{message}\n"))),
        None => eprintln!("{message}"),
    }
}

/// Forwards console messages as `output` events. The messages of `warn` and `error` have the
/// prefixes the console prints, if it prints them (see
/// [`cpp_builtins::set_console_level_prefixes`]). `group` and `groupCollapsed` start a group of events, with
/// the label as the output, and `groupEnd` ends one. The adapter sends each event, located at the
/// position of the console call. If the adapter can't be called, the event is sent without a
/// location.
fn console_sink(cx: *mut js::native::RawJSContext, level: ConsoleLevel, message: &str) {
    let (category, prefix, group) = match level {
        ConsoleLevel::Warn => ("stderr", "Warn: ", ""),
        ConsoleLevel::Error => ("stderr", "Error: ", ""),
        ConsoleLevel::Log | ConsoleLevel::Info | ConsoleLevel::Debug => ("stdout", "", ""),
        ConsoleLevel::Group => ("stdout", "", "start"),
        ConsoleLevel::GroupCollapsed => ("stdout", "", "startCollapsed"),
        ConsoleLevel::GroupEnd => ("stdout", "", "end"),
    };
    let Some(client) = current_client() else {
        return;
    };
    let prefix = if cpp_builtins::console_level_prefixes() {
        prefix
    } else {
        ""
    };
    let output = if level == ConsoleLevel::GroupEnd {
        String::new()
    } else {
        format!("{prefix}{message}\n")
    };
    // SAFETY: the console passes the context of its call, with the caller's realm entered.
    if !unsafe { client.located_output(cx, category, &output, group) } {
        let mut body = json!({ "category": category, "output": output });
        if !group.is_empty() {
            body["group"] = group.into();
        }
        client.send(json!({ "type": "event", "event": "output", "body": body }).to_string());
    }
}

/// Request an interrupt whenever a message arrives on a native connection, and add
/// [`on_interrupt`] to the context's interrupt callbacks.
#[cfg(not(target_arch = "wasm32"))]
fn request_interrupts(runtime: &Runtime) {
    crate::native::threads::set_interrupt_handle(Some(js::context::InterruptHandle::new(
        runtime.mozjs_rt(),
    )));
    if !INTERRUPT_CALLBACK_ADDED.with(|added| added.replace(true)) {
        let scope = runtime.default_global();
        // SAFETY: `on_interrupt` is a function, valid for the context's lifetime.
        unsafe { js::context::add_interrupt_callback(&scope, Some(on_interrupt)) };
    }
}

/// The interrupt callback requested when a message or a client arrives while JS runs.
///
/// While the adapter isn't running, this passes the messages that have arrived to the adapter,
/// with the active event loop active, so a `pause` request can stop running code. A `listen`
/// session without a client attaches a client that connected. Microtasks queued meanwhile stay
/// queued and run at the next drain. Nothing is passed while no event loop is active.
///
/// While the adapter runs (see [`enter_adapter`]), messages aren't passed to it. They are moved
/// to the client's `pending` queue, and [`leave_adapter`] requests another interrupt for them.
/// If one of them is a `pause`, `terminate` or `disconnect` request, or the end of the
/// connection, and debuggee code that the adapter called is running, such as an `evaluate`
/// expression or a breakpoint condition, this returns `false`. That ends the debuggee code
/// uncatchably, and the adapter's evaluation completes with `null`. If the adapter's own code is
/// running, another interrupt is requested instead.
///
/// Once the client terminated the debuggee, this requests the next interrupt, and returns `false`,
/// which ends the running code uncatchably, unless the adapter is running.
#[cfg(not(target_arch = "wasm32"))]
unsafe extern "C" fn on_interrupt(raw_cx: *mut js::native::RawJSContext) -> bool {
    let adapter_running = ADAPTER_DEPTH.with(Cell::get) > 0;
    if terminated() {
        crate::native::threads::request_interrupt();
        return adapter_running;
    }
    let Some(session) = current_session() else {
        return true;
    };
    let client = session.client.borrow().clone();
    if adapter_running {
        INTERRUPT_DEFERRED.with(|deferred| deferred.set(true));
        if let Some(client) = client.filter(|client| client.take_arrived()) {
            // SAFETY: SpiderMonkey calls interrupt callbacks with a valid context.
            let current = unsafe { js::debug::current_global(raw_cx) };
            if current.is_some() && current != client.global_ptr() {
                return false;
            }
            crate::native::threads::request_interrupt();
        }
        return true;
    }
    if client.is_none() {
        // SAFETY: SpiderMonkey calls interrupt callbacks with a valid context and a realm
        // entered.
        unsafe { session.attach_arrived_client(raw_cx) };
    }
    if let Some(client) = current_client() {
        core_runtime::event_loop::with_active_event_loop(|event_loop| {
            // SAFETY: SpiderMonkey calls interrupt callbacks with a valid context and a realm
            // entered.
            unsafe { client.dispatch_received(raw_cx, event_loop, false) }
        });
    }
    !terminated()
}

/// Record that an adapter call starts: `handleMessage`, `handleConsole`, or one of the adapter's
/// `Debugger` hooks. Calls nest, and each ends with [`leave_adapter`].
pub(crate) fn enter_adapter() {
    ADAPTER_DEPTH.with(|depth| depth.set(depth.get() + 1));
}

/// Record that an adapter call ended. Once none is left, an interrupt that [`on_interrupt`]
/// deferred is requested again, so messages that arrived meanwhile are passed to the adapter.
pub(crate) fn leave_adapter() {
    let depth = ADAPTER_DEPTH.with(|depth| {
        let left = depth.get().saturating_sub(1);
        depth.set(left);
        left
    });
    #[cfg(not(target_arch = "wasm32"))]
    if depth == 0 && INTERRUPT_DEFERRED.with(|deferred| deferred.replace(false)) {
        crate::native::threads::request_interrupt();
    }
    #[cfg(target_arch = "wasm32")]
    let _ = depth;
}

/// Report on stderr that a client sent no message within [`HANDSHAKE_TIMEOUT`].
fn report_silent_client() {
    eprintln!(
        "debugger: the client sent no message within {} s, closing the connection",
        HANDSHAKE_TIMEOUT.as_secs()
    );
}

/// A failed response to `request` with `message` as its error.
fn error_response(request: &serde_json::Value, message: &str) -> String {
    json!({
        "type": "response",
        "request_seq": request["seq"],
        "command": request["command"],
        "success": false,
        "message": message,
    })
    .to_string()
}
