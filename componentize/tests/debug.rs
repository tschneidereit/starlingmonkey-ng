// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Components built with `debug`, debugged by a minimal DAP client that
//! exchanges messages framed by `dap_framing` over TCP on a thread of its own,
//! and components built without it.

mod shared;

use {
    serde_json::{json, Value},
    std::{
        collections::VecDeque,
        io::{self, BufReader},
        net::{Ipv4Addr, TcpListener, TcpStream},
        path::Path,
        thread,
        time::{Duration, Instant},
    },
    tokio::sync::OnceCell,
    wasmtime::{
        component::{Component, Linker},
        Engine, Store,
    },
    wasmtime_wasi::{p2::pipe::MemoryOutputPipe, FsPerms, WasiCtxBuilder},
    wasmtime_wasi_http::p3::bindings::Service,
    wit_name_mapping::same_interface,
};

wasmtime::component::bindgen!({
    path: "tests/fixtures/debuggee.wit",
    world: "debuggee",
    exports: { default: async },
});

static ENGINE: std::sync::LazyLock<Engine> = std::sync::LazyLock::new(shared::engine);

/// How long the DAP client waits for a message, and the test for a call into
/// the guest.
const TIMEOUT: Duration = Duration::from_secs(60);

/// A `fetch` listener answering `42`.
const HANDLER: &str = "addEventListener('fetch', (event) => {
  event.respondWith(new Response(String(6 * 7)));
});
";

/// The async export's module name, which is its script URL.
const EXPORT_PATH: &str = "/debug/export.js";

/// The implementation of `debuggee`'s exports. Line 3 of `compute` runs after a
/// timer turn, and line 6 is the body of `twice`.
const EXPORT: &str = "export async function compute(v) {
  await new Promise((resolve) => setTimeout(resolve, 1));
  return v * 2;
}
export function twice(v) {
  return v * 2;
}
";

/// Componentize `js`, named `name`, against the world `world` of the WIT source
/// `wit`.
async fn build(wit: &str, world: &str, name: &str, js: &str, debug: bool) -> Vec<u8> {
    shared::componentize_with(
        componentize::Wit::String(wit),
        Some(world),
        componentize::JsSource { name, text: js },
        &componentize::ComponentizeOptions {
            debug,
            ..Default::default()
        },
    )
    .await
    .unwrap_or_else(|e| panic!("componentizing the `{world}` world: {e:#}"))
    .component
}

/// A WASI context with the host network and `STARLING_DEBUG` set to `debug`,
/// whose stderr goes to the returned pipe. `root`, if set, is preopened
/// read-only as `/`.
fn debug_wasi(debug: &str, root: Option<&Path>) -> (shared::Wasi, MemoryOutputPipe) {
    let stderr = MemoryOutputPipe::new(64 * 1024);
    let mut builder = WasiCtxBuilder::new();
    builder
        .inherit_stdout()
        .stderr(stderr.clone())
        .env("STARLING_DEBUG", debug)
        .inherit_network()
        .allow_tcp(true);
    if let Some(root) = root {
        builder
            .preopened_dir(root, "/", FsPerms::ReadOnly)
            .expect("preopening the root directory");
    }
    (shared::Wasi::from_builder(&mut builder), stderr)
}

/// A store for a serve component with `wasi`.
fn http_store(wasi: shared::Wasi) -> Store<shared::HttpCtx> {
    Store::new(
        &ENGINE,
        shared::HttpCtx {
            wasi,
            http: wasmtime_wasi_http::WasiHttpCtx::new(),
            hooks: shared::UpstreamHooks { body: "" },
        },
    )
}

/// The prefix of the line the guest writes to stderr once its debug listener
/// listens.
const LISTENING: &str = "debugger listening on 127.0.0.1:";

/// Wait until `stderr` reports that the guest's debug listener listens, and
/// return the listener's port.
fn debug_port(stderr: &MemoryOutputPipe) -> u16 {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let text = shared::pipe_text(stderr);
        let line = text
            .split_once(LISTENING)
            .and_then(|(_, rest)| rest.split_once('\n'));
        if let Some((port, _)) = line {
            return port.trim().parse().expect("a port number");
        }
        assert!(Instant::now() < deadline, "no debug listener\n{text}");
        thread::sleep(Duration::from_millis(20));
    }
}

/// A DAP client on one TCP connection.
struct Dap {
    writer: TcpStream,
    reader: BufReader<TcpStream>,
    /// Messages read while waiting for a different one.
    backlog: VecDeque<Value>,
    next_seq: i64,
}

impl Dap {
    fn new(stream: TcpStream) -> Dap {
        stream.set_read_timeout(Some(TIMEOUT)).unwrap();
        stream.set_nodelay(true).unwrap();
        Dap {
            reader: BufReader::new(stream.try_clone().unwrap()),
            writer: stream,
            backlog: VecDeque::new(),
            next_seq: 1,
        }
    }

    /// Connect to the debug listener on `port`.
    fn connect(port: u16) -> Dap {
        Dap::new(
            TcpStream::connect((Ipv4Addr::LOCALHOST, port))
                .expect("connecting to the debug listener failed"),
        )
    }

    /// Accept a debuggee's connection on `listener`.
    fn accept(listener: &TcpListener) -> Dap {
        listener.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + TIMEOUT;
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    return Dap::new(stream);
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "the debuggee did not connect");
                    thread::sleep(Duration::from_millis(20));
                }
                Err(error) => panic!("accepting the debuggee's connection failed: {error}"),
            }
        }
    }

    /// Send a request and return its `seq`.
    fn send(&mut self, command: &str, arguments: Value) -> i64 {
        let seq = self.next_seq;
        self.next_seq += 1;
        let body = json!({
            "seq": seq,
            "type": "request",
            "command": command,
            "arguments": arguments,
        })
        .to_string();
        dap_framing::write_message(&mut self.writer, &body).expect("writing a request failed");
        seq
    }

    /// Read the next message from the connection.
    fn read(&mut self) -> Value {
        let body = dap_framing::read_message(&mut self.reader)
            .expect("reading a message failed")
            .expect("the debuggee closed the connection");
        serde_json::from_str(&body).expect("the adapter sent invalid JSON")
    }

    /// The first message matching `matches`, read from the backlog first. Other
    /// messages stay queued.
    fn take(&mut self, matches: impl Fn(&Value) -> bool) -> Value {
        if let Some(index) = self.backlog.iter().position(&matches) {
            return self.backlog.remove(index).unwrap();
        }
        loop {
            let message = self.read();
            if matches(&message) {
                return message;
            }
            self.backlog.push_back(message);
        }
    }

    /// Send a request, assert that it succeeded, and return the response body.
    fn request(&mut self, command: &str, arguments: Value) -> Value {
        let seq = self.send(command, arguments);
        let response =
            self.take(|message| message["type"] == "response" && message["request_seq"] == seq);
        assert_eq!(response["success"], true, "`{command}` failed: {response}");
        response["body"].clone()
    }

    /// The body of the first `name` event.
    fn event(&mut self, name: &str) -> Value {
        self.take(|message| message["type"] == "event" && message["event"] == name)["body"].clone()
    }

    /// Configure the session with a breakpoint on `line` of `path`, wait for it
    /// to be hit, check the top frame, and continue.
    fn stop_at_and_continue(&mut self, path: &str, line: u32) {
        self.configure(path, line);
        assert_eq!(self.event("stopped")["reason"], "breakpoint");
        let trace = self.request("stackTrace", json!({ "threadId": 1 }));
        let frame = &trace["stackFrames"][0];
        assert_eq!(frame["line"], line, "{frame}");
        assert_eq!(frame["source"]["path"], path, "{frame}");
        self.request("continue", json!({ "threadId": 1 }));
    }

    /// Configure the session with a breakpoint on `line` of `path`.
    fn configure(&mut self, path: &str, line: u32) {
        self.request(
            "initialize",
            json!({
                "adapterID": "starling",
                "linesStartAt1": true,
                "columnsStartAt1": true,
                "pathFormat": "path",
            }),
        );
        self.request("attach", json!({}));
        self.event("initialized");
        self.request(
            "setBreakpoints",
            json!({ "source": { "path": path }, "breakpoints": [{ "line": line }] }),
        );
        self.request("configurationDone", json!({}));
    }
}

/// Serve `component` with `STARLING_DEBUG=listen:0,wait` and `root` preopened
/// as `/`, and send `GET /` while a DAP client stops at a breakpoint on `line`
/// of `path` and continues. Returns the response.
async fn serve_stopping_at(
    component: &[u8],
    root: Option<&Path>,
    path: String,
    line: u32,
) -> anyhow::Result<(u16, String)> {
    let component = Component::new(&ENGINE, component)?;
    let (wasi, stderr) = debug_wasi("listen:0,wait", root);
    let mut store = http_store(wasi);
    let service = Service::instantiate_async(
        &mut store,
        &component,
        &shared::http_linker(&ENGINE, &component),
    )
    .await?;
    let client_stderr = stderr.clone();
    let client = thread::spawn(move || {
        let mut dap = Dap::connect(debug_port(&client_stderr));
        dap.stop_at_and_continue(&path, line);
        dap
    });
    let response = tokio::time::timeout(
        TIMEOUT,
        shared::handle_on(&mut store, &service, "GET", "/", ""),
    )
    .await;
    // The client is joined first, so its failed assertion is reported instead
    // of the timeout of the call it left waiting.
    let _dap = client.join().expect("the DAP client failed");
    let response = response
        .unwrap_or_else(|_| panic!("no response\n{}", shared::pipe_text(&stderr)))?
        .map_err(|code| anyhow::anyhow!("handler errored: {code:?}"))?;
    Ok(response)
}

/// The input path of the CLI test's entry module, relative to the crate
/// directory, which the tests run in.
const ENTRY: &str = "tests/fixtures/debug_entry.js";

/// `starling-componentize --debug` builds a component that imports
/// `wasi:sockets/types`, and names an entry module given by a relative path by
/// its path in the guest, so a breakpoint set on the file binds.
#[tokio::test]
async fn cli_debug_binds_breakpoints_in_a_relatively_named_entry_module() -> anyhow::Result<()> {
    if shared::needs_wasip3() {
        return Ok(());
    }
    let output =
        std::env::temp_dir().join(format!("starling-debug-entry-{}.wasm", std::process::id()));
    let output_arg = output.to_str().expect("a UTF-8 path");
    let cli = shared::run_cli(
        &[
            "--export-http",
            "-q",
            "componentize",
            ENTRY,
            "--debug",
            "-o",
            output_arg,
        ],
        None,
    );
    assert!(
        cli.status.success(),
        "{}",
        String::from_utf8_lossy(&cli.stderr)
    );
    let component = std::fs::read(&output)?;
    std::fs::remove_file(&output)?;
    let (imports, _) = shared::surface(&component);
    assert!(
        imports
            .iter()
            .any(|i| same_interface(i, "wasi:sockets/types@0.3.0")),
        "{imports:?}"
    );

    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(ENTRY)
        .to_str()
        .expect("a UTF-8 path")
        .to_string();
    let response = serve_stopping_at(&component, None, path, 7).await?;
    assert_eq!(response, (200, "42".to_string()));
    Ok(())
}

/// The input path, relative to the crate directory, of an entry module that names
/// a source map file.
const MAPPED_ENTRY: &str = "tests/fixtures/debug_entry_mapped.js";

/// The input path, relative to the crate directory, of an entry module with an
/// inline source map.
const INLINE_MAPPED_ENTRY: &str = "tests/fixtures/debug_entry_inline_mapped.js";

/// The directory of the test fixtures, the default base directory of the
/// entry modules in it.
fn fixtures() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

/// Componentize `entry` with `--debug` and `extra_args` into a file named after
/// `name`, and serve the component, with [`fixtures`] preopened as `/` if
/// `mounted` is set, while a DAP client stops at a breakpoint on `line` of
/// `file` in [`fixtures`]. Returns the response.
async fn serve_entry_stopping_at(
    name: &str,
    entry: &str,
    extra_args: &[&str],
    mounted: bool,
    file: &str,
    line: u32,
) -> anyhow::Result<(u16, String)> {
    let output =
        std::env::temp_dir().join(format!("starling-debug-{name}-{}.wasm", std::process::id()));
    let output_arg = output.to_str().expect("a UTF-8 path");
    let mut args = vec!["--export-http", "-q", "componentize", entry, "--debug"];
    args.extend_from_slice(extra_args);
    args.extend_from_slice(&["-o", output_arg]);
    let cli = shared::run_cli(&args, None);
    assert!(
        cli.status.success(),
        "{}",
        String::from_utf8_lossy(&cli.stderr)
    );
    let component = std::fs::read(&output)?;
    std::fs::remove_file(&output)?;
    let root = fixtures();
    let path = root.join(file).to_str().expect("a UTF-8 path").to_string();
    serve_stopping_at(&component, mounted.then_some(root.as_path()), path, line).await
}

/// A debuggable component reads the source map file named by its entry module
/// from the base directory mounted at `/`, so a breakpoint binds in the
/// original source.
#[tokio::test]
async fn source_map_files_are_read_from_the_mounted_base_directory() -> anyhow::Result<()> {
    if shared::needs_wasip3() {
        return Ok(());
    }
    let response = serve_entry_stopping_at(
        "mapped",
        MAPPED_ENTRY,
        &[],
        true,
        "debug_entry_mapped.ts",
        3,
    )
    .await?;
    assert_eq!(response, (200, "42".to_string()));
    Ok(())
}

/// A debuggable component whose base directory isn't mounted doesn't find the
/// source map file named by its entry module, and stops at a breakpoint in the
/// entry module itself.
#[tokio::test]
async fn source_map_files_are_not_found_if_the_base_directory_is_not_mounted() -> anyhow::Result<()>
{
    if shared::needs_wasip3() {
        return Ok(());
    }
    let response = serve_entry_stopping_at(
        "unmounted",
        MAPPED_ENTRY,
        &[],
        false,
        "debug_entry_mapped.js",
        7,
    )
    .await?;
    assert_eq!(response, (200, "42".to_string()));
    Ok(())
}

/// A debuggable component whose filesystem API is disabled doesn't read the
/// source map file named by its entry module, and stops at a breakpoint in the
/// entry module itself.
#[tokio::test]
async fn source_map_files_are_not_read_if_the_filesystem_is_disabled() -> anyhow::Result<()> {
    if shared::needs_wasip3() {
        return Ok(());
    }
    let response = serve_entry_stopping_at(
        "no-filesystem",
        MAPPED_ENTRY,
        &["--disable", "filesystem"],
        true,
        "debug_entry_mapped.js",
        7,
    )
    .await?;
    assert_eq!(response, (200, "42".to_string()));
    Ok(())
}

/// A debuggable component whose filesystem API is disabled reads a source map
/// from a `data:` URL, so a breakpoint binds in the original source.
#[tokio::test]
async fn inline_source_maps_are_read_if_the_filesystem_is_disabled() -> anyhow::Result<()> {
    if shared::needs_wasip3() {
        return Ok(());
    }
    let response = serve_entry_stopping_at(
        "inline",
        INLINE_MAPPED_ENTRY,
        &["--disable", "filesystem"],
        false,
        "debug_entry_mapped.ts",
        3,
    )
    .await?;
    assert_eq!(response, (200, "42".to_string()));
    Ok(())
}

/// An entry module outside the base directory, given by an absolute path, is
/// named by that path, so a breakpoint set on the file binds.
#[tokio::test]
async fn an_absolute_entry_path_outside_the_base_directory_binds_breakpoints() -> anyhow::Result<()>
{
    if shared::needs_wasip3() {
        return Ok(());
    }
    let entry = fixtures().join("debug_entry.js");
    let response = serve_entry_stopping_at(
        "outside",
        entry.to_str().expect("a UTF-8 path"),
        &["--base-directory", "tests/fixtures/cli"],
        false,
        "debug_entry.js",
        7,
    )
    .await?;
    assert_eq!(response, (200, "42".to_string()));
    Ok(())
}

/// [`EXPORT`] componentized against `debuggee` with `debug` or without, each
/// built once.
async fn debuggee_component(debug: bool) -> &'static Component {
    static DEBUG: OnceCell<Result<Component, String>> = OnceCell::const_new();
    static PLAIN: OnceCell<Result<Component, String>> = OnceCell::const_new();
    shared::build_once(if debug { &DEBUG } else { &PLAIN }, async move {
        let component = build(
            include_str!("fixtures/debuggee.wit"),
            "debuggee",
            EXPORT_PATH,
            EXPORT,
            debug,
        )
        .await;
        Component::new(&ENGINE, &component).expect("compiling the component")
    })
    .await
}

/// An instance of [`EXPORT`] componentized against `debuggee` with `debug`,
/// with `STARLING_DEBUG` set to `starling_debug`, the pipe its stderr goes to,
/// and the component's import names.
async fn debuggee(
    debug: bool,
    starling_debug: &str,
) -> anyhow::Result<(Store<shared::Ctx>, Debuggee, MemoryOutputPipe, Vec<String>)> {
    let component = debuggee_component(debug).await;
    let imports = component
        .component_type()
        .imports(&ENGINE)
        .map(|(name, _)| name.to_string())
        .collect();
    let (wasi, stderr) = debug_wasi(starling_debug, None);
    let mut linker = Linker::new(&ENGINE);
    componentize::add_wasi(&mut linker)?;
    componentize::trap_unsatisfied_imports(&ENGINE, component, &mut linker, &[])?;
    let mut store = Store::new(&ENGINE, shared::Ctx { wasi });
    let instance = DebuggeePre::new(linker.instantiate_pre(component)?)?
        .instantiate_async(&mut store)
        .await?;
    Ok((store, instance, stderr, imports))
}

#[tokio::test]
async fn async_exports_connect_and_pause() -> anyhow::Result<()> {
    if shared::needs_wasip3() {
        return Ok(());
    }
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let port = listener.local_addr()?.port();
    let (mut store, instance, stderr, _) =
        debuggee(true, &format!("connect:127.0.0.1:{port}")).await?;
    let client = thread::spawn(move || {
        let mut dap = Dap::accept(&listener);
        dap.stop_at_and_continue(EXPORT_PATH, 3);
        dap
    });
    let result = tokio::time::timeout(
        TIMEOUT,
        store.run_concurrent(async |accessor| instance.call_compute(accessor, 21).await),
    )
    .await;
    // The client is joined first, so its failed assertion is reported instead
    // of the timeout of the call it left waiting.
    let _dap = client.join().expect("the DAP client failed");
    let result =
        result.unwrap_or_else(|_| panic!("no result\n{}", shared::pipe_text(&stderr)))??;
    assert_eq!(result, 42, "{}", shared::pipe_text(&stderr));
    Ok(())
}

/// A call to the synchronous export before any call to the async one doesn't
/// start a session, and the next call to the async export does.
#[tokio::test]
async fn a_sync_export_called_first_does_not_start_a_session() -> anyhow::Result<()> {
    if shared::needs_wasip3() {
        return Ok(());
    }
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();
    let (mut store, instance, stderr, _) =
        debuggee(true, &format!("connect:127.0.0.1:{port}")).await?;
    let doubled = tokio::time::timeout(TIMEOUT, instance.call_twice(&mut store, 21))
        .await
        .unwrap_or_else(|_| panic!("no result\n{}", shared::pipe_text(&stderr)))?;
    assert_eq!(doubled, 42, "{}", shared::pipe_text(&stderr));
    assert_eq!(
        listener.accept().map(|_| ()).unwrap_err().kind(),
        io::ErrorKind::WouldBlock,
        "{}",
        shared::pipe_text(&stderr)
    );
    let client = thread::spawn(move || {
        let mut dap = Dap::accept(&listener);
        dap.stop_at_and_continue(EXPORT_PATH, 3);
        dap
    });
    let result = tokio::time::timeout(
        TIMEOUT,
        store.run_concurrent(async |accessor| instance.call_compute(accessor, 21).await),
    )
    .await;
    // The client is joined first, so its failed assertion is reported instead
    // of the timeout of the call it left waiting.
    let _dap = client.join().expect("the DAP client failed");
    let result =
        result.unwrap_or_else(|_| panic!("no result\n{}", shared::pipe_text(&stderr)))??;
    assert_eq!(result, 42, "{}", shared::pipe_text(&stderr));
    Ok(())
}

/// The module name of [`CLI`].
const CLI_PATH: &str = "/debug/cli.js";

/// A `wasi:cli/run` application. Line 2 runs once.
const CLI: &str = "export async function run() {
  const n = 41 + 1;
  await new Promise((resolve) => setTimeout(resolve, 1));
  console.log(n);
}
";

/// The first `wasi:cli/run` call of a debuggable component starts a session.
#[tokio::test]
async fn cli_run_starts_a_session() -> anyhow::Result<()> {
    if shared::needs_wasip3() {
        return Ok(());
    }
    let component = build(
        include_str!("fixtures/cli_run.wit"),
        "command",
        CLI_PATH,
        CLI,
        true,
    )
    .await;
    let component = Component::new(&ENGINE, &component)?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let port = listener.local_addr()?.port();
    let (wasi, stderr) = debug_wasi(&format!("connect:127.0.0.1:{port}"), None);
    let mut store = Store::new(&ENGINE, shared::Ctx { wasi });
    let mut linker = Linker::new(&ENGINE);
    componentize::add_wasi(&mut linker)?;
    componentize::trap_unsatisfied_imports(&ENGINE, &component, &mut linker, &[])?;
    let client = thread::spawn(move || {
        let mut dap = Dap::accept(&listener);
        dap.stop_at_and_continue(CLI_PATH, 2);
        dap
    });
    let result = tokio::time::timeout(
        TIMEOUT,
        shared::call_cli_run(&mut store, &component, &linker),
    )
    .await;
    // The client is joined first, so its failed assertion is reported instead
    // of the timeout of the call it left waiting.
    let _dap = client.join().expect("the DAP client failed");
    let result = result.unwrap_or_else(|_| panic!("no result\n{}", shared::pipe_text(&stderr)))?;
    assert_eq!(result, Ok(()), "{}", shared::pipe_text(&stderr));
    Ok(())
}

/// A breakpoint hit in a synchronous export is skipped with an `output` event,
/// and the call returns. A call to the async export starts the session, and the
/// queued event is written during a later call to it.
#[tokio::test]
async fn sync_exports_skip_breakpoints() -> anyhow::Result<()> {
    if shared::needs_wasip3() {
        return Ok(());
    }
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let port = listener.local_addr()?.port();
    let (mut store, instance, stderr, _) =
        debuggee(true, &format!("connect:127.0.0.1:{port}")).await?;
    let client = thread::spawn(move || {
        let mut dap = Dap::accept(&listener);
        dap.configure(EXPORT_PATH, 6);
        let output = dap.take(|message| {
            message["event"] == "output"
                && message["body"]["output"]
                    .as_str()
                    .is_some_and(|output| output.contains("cannot pause"))
        });
        assert!(
            !dap.backlog
                .iter()
                .any(|message| message["event"] == "stopped"),
            "{output}"
        );
        dap
    });
    let results = tokio::time::timeout(TIMEOUT, async {
        let first = store
            .run_concurrent(async |accessor| instance.call_compute(accessor, 21).await)
            .await??;
        let doubled = instance.call_twice(&mut store, 21).await?;
        let last = store
            .run_concurrent(async |accessor| instance.call_compute(accessor, 1).await)
            .await??;
        anyhow::Ok((first, doubled, last))
    })
    .await;
    // The client is joined first, so its failed assertion is reported instead
    // of the timeout of the call it left waiting.
    let _dap = client.join().expect("the DAP client failed");
    let results =
        results.unwrap_or_else(|_| panic!("no result\n{}", shared::pipe_text(&stderr)))?;
    assert_eq!(results, (42, 42, 2), "{}", shared::pipe_text(&stderr));
    Ok(())
}

/// Without `debug`, a `wasi:sockets` interface the world imports itself is
/// kept, the others are stubbed, and `STARLING_DEBUG` is ignored.
#[tokio::test]
async fn world_sockets_import_is_kept_without_debug() -> anyhow::Result<()> {
    if shared::needs_wasip3() {
        return Ok(());
    }
    let (mut store, instance, stderr, imports) = debuggee(false, "listen:0,wait").await?;
    let sockets: Vec<&String> = imports
        .iter()
        .filter(|i| i.starts_with("wasi:sockets/"))
        .collect();
    assert!(
        matches!(&sockets[..], [types] if same_interface(types, "wasi:sockets/types@0.3.0")),
        "{imports:?}"
    );
    let result = tokio::time::timeout(
        TIMEOUT,
        store.run_concurrent(async |accessor| instance.call_compute(accessor, 21).await),
    )
    .await
    .unwrap_or_else(|_| panic!("no result\n{}", shared::pipe_text(&stderr)))??;
    assert_eq!(result, 42, "{}", shared::pipe_text(&stderr));
    assert!(
        !shared::pipe_text(&stderr).contains("debugger"),
        "{}",
        shared::pipe_text(&stderr)
    );
    Ok(())
}

/// Disabling `sockets` stubs the `wasi:sockets` interfaces the world imports
/// itself.
#[tokio::test]
async fn disabling_sockets_stubs_the_worlds_sockets_imports() -> anyhow::Result<()> {
    if shared::needs_wasip3() {
        return Ok(());
    }
    let component = shared::componentize_with(
        componentize::Wit::String(include_str!("fixtures/debuggee.wit")),
        Some("debuggee"),
        componentize::JsSource {
            name: EXPORT_PATH,
            text: EXPORT,
        },
        &componentize::ComponentizeOptions {
            disabled: &[componentize::finalize::WasiApiSet::Sockets],
            ..Default::default()
        },
    )
    .await?
    .component;
    let (imports, _) = shared::surface(&component);
    assert!(
        !imports.iter().any(|i| i.starts_with("wasi:sockets/")),
        "{imports:?}"
    );
    Ok(())
}

/// A debuggable component keeps the `wasi:sockets` imports, so disabling them
/// with `debug` is refused.
#[tokio::test]
async fn debug_with_sockets_disabled_is_refused() {
    if shared::needs_wasip3() {
        return;
    }
    let error = shared::componentize_with(
        componentize::Wit::String(include_str!("fixtures/serve.wit")),
        Some("serve"),
        HANDLER,
        &componentize::ComponentizeOptions {
            disabled: &[componentize::finalize::WasiApiSet::Sockets],
            debug: true,
            ..Default::default()
        },
    )
    .await
    .err()
    .expect("`debug` with `sockets` disabled must be refused");
    assert!(
        format!("{error:#}").contains("the `sockets` feature cannot be disabled"),
        "{error:#}"
    );
}
