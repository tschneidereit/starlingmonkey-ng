// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Starting and observing the processes the debugger tests debug: the native `starlingmonkey`
//! binary and the p3 component under `wasmtime run`.

use std::io::{BufRead, BufReader, Read};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::json;

use crate::dap::Dap;
use crate::{bind_local, full_request_within, wasm_serve, PATIENCE};

/// How long one wait for a message, an output line or a process may take. `debugmozjs` builds and
/// GC zeal runs are slow.
pub const TIMEOUT: Duration = Duration::from_secs(60);

/// The prefix of the line a debug listener prints once it listens, which its port follows.
pub const LISTENING: &str = "debugger listening on 127.0.0.1:";

/// The prefix of the line `starlingmonkey --serve` prints once it listens, which its port follows.
pub const SERVING: &str = "serving on http://127.0.0.1:";

/// Line 3 runs three times. The script logs `total 3`.
pub const LOOP: &[&str] = &[
    "let total = 0;",
    "for (let i = 0; i < 3; i++) {",
    "  total += i;",
    "}",
    "console.log(`total ${total}`);",
];

/// Line 3 awaits a 50 ms timer inside `work`. The script logs `3`.
pub const AWAIT: &[&str] = &[
    "async function work() {",
    "  const a = 1;",
    "  await new Promise((r) => setTimeout(r, 50));",
    "  const b = 2;",
    "  return a + b;",
    "}",
    "work().then((v) => console.log(v));",
];

/// Line 3 returns inside `add(1, 41)`.
pub const INSPECT: &[&str] = &[
    "function add(a, b) {",
    "  let sum = a + b;",
    "  return sum;",
    "}",
    "const point = { x: 1, y: [2, 3] };",
    "console.log(add(point.x, 41));",
];

/// A `fetch` handler that computes its response on line 2.
pub const HANDLER: &[&str] = &[
    "addEventListener('fetch', (e) => {",
    "  const n = 41 + 1;",
    "  e.respondWith(new Response(String(n)));",
    "});",
];

/// A `fetch` handler whose response settles once it resumes from a `debugger;` statement on line 4,
/// in a timer.
pub const PAUSING_RESPONSE: &[&str] = &[
    "addEventListener('fetch', (e) => {",
    "  e.respondWith(new Promise((resolve) => {",
    "    setTimeout(() => {",
    "      debugger;",
    "      resolve(new Response('resumed'));",
    "    }, 0);",
    "  }));",
    "});",
];

/// Returns the source of a `fetch` handler that logs the path of each request. A request to
/// `/pause` stops at a `debugger;` statement on line 5. A request to `/slow` is answered with the
/// response of a `fetch` from `upstream` on 127.0.0.1, and any other request with its path.
pub fn pausing_handler(upstream: u16) -> String {
    source(&[
        "addEventListener('fetch', (e) => {",
        "  const path = new URL(e.request.url).pathname;",
        "  console.log(path);",
        "  if (path === '/pause') {",
        "    debugger;",
        "  }",
        &format!(
            "  e.respondWith(path === '/slow' ? fetch('http://127.0.0.1:{upstream}/') : new Response(path));"
        ),
        "});",
    ])
}

/// The debuggee a scenario runs.
pub enum Debuggee {
    /// The `starlingmonkey` binary at this path, run in the directory of the scripts.
    Native(PathBuf),
    /// The p3 component at this path, under `wasmtime run` with the directory of the scripts
    /// preopened as `/`.
    Wasm(PathBuf),
}

impl Debuggee {
    /// Returns the path by which the debuggee names the file `name` in `dir`.
    pub fn path(&self, dir: &Path, name: &str) -> PathBuf {
        match self {
            Debuggee::Native(_) => dir.join(name),
            Debuggee::Wasm(_) => Path::new("/").join(name),
        }
    }

    /// Returns the directory that the URLs of the scripts in `dir` start with. Natively, the URL of
    /// the entry script is its canonical path.
    pub fn remote_root(&self, dir: &Path) -> PathBuf {
        match self {
            Debuggee::Native(_) => std::fs::canonicalize(dir).unwrap(),
            Debuggee::Wasm(_) => PathBuf::from("/"),
        }
    }

    /// Returns a command that runs the debuggee on the scripts in `dir`. Arguments added to it go
    /// to the debuggee.
    pub fn command(&self, dir: &Path) -> Command {
        match self {
            Debuggee::Native(binary) => {
                let mut command = Command::new(binary);
                command.current_dir(dir);
                command
            }
            Debuggee::Wasm(component) => wasmtime_run(component, dir),
        }
    }

    /// Start the debuggee with `--debug=stdio <args>` on the scripts in `dir`, and return its
    /// client.
    pub fn dap(&self, dir: &Path, args: &[&str]) -> Dap {
        Dap::spawn(self.command(dir), args)
    }

    /// Start the debuggee with `--debug=<debug>` on the script `name` in `dir`, with stdout and
    /// stderr piped.
    pub fn spawn(&self, dir: &Path, debug: &str, name: &str) -> Spawned {
        let mut command = self.command(dir);
        command
            .arg(format!("--debug={debug}"))
            .arg(self.path(dir, name));
        spawn_piped(command)
    }
}

/// Returns `lines` as the source of a script, one per line, so line `n` is `lines[n - 1]`.
pub fn source(lines: &[&str]) -> String {
    lines.join("\n") + "\n"
}

/// Write [`source`] of `lines` to `dir/name`, and return the file's path.
pub fn write_script(dir: &Path, name: &str, lines: &[&str]) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, source(lines)).unwrap();
    path
}

/// Send `GET /` to the server on `port` from a thread, and return the thread, which yields the
/// response body with any chunked framing decoded.
pub fn get(port: u16) -> JoinHandle<String> {
    get_path(port, "/")
}

/// Like [`get`], but for `path`.
pub fn get_path(port: u16, path: &'static str) -> JoinHandle<String> {
    std::thread::spawn(move || {
        let response = full_request_within(port, "GET", path, "", PATIENCE)
            .unwrap_or_else(|| panic!("no response from port {port} within {PATIENCE:?}"));
        wasm_serve::message_body(&response)
    })
}

/// Stop in the [`HANDLER`] on line 2 while serving a request, and let the request finish with
/// `42`.
pub fn stop_in_handler_and_continue(dap: &mut Dap, port: u16) {
    let response = get(port);
    assert_eq!(dap.event("stopped")["reason"], "breakpoint");
    assert_eq!(dap.top_frame().1, 2);
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(response.join().unwrap(), "42");
}

/// A port on 127.0.0.1 that refuses connections. Its listener was closed after accepting a
/// connection, and that connection stays open while this lives, which keeps binds to port 0 from
/// picking the port. A `TcpListener` can still bind it.
pub struct RefusingPort {
    pub port: u16,
    /// The two ends of the connection.
    _connection: [TcpStream; 2],
}

impl RefusingPort {
    /// Returns a new listener on the port.
    pub fn listen(&self) -> TcpListener {
        TcpListener::bind((Ipv4Addr::LOCALHOST, self.port)).unwrap()
    }
}

/// Returns a [`RefusingPort`] on a port the system picks.
pub fn refusing_port() -> RefusingPort {
    refuse(bind_local().0)
}

/// Close `listener`, which must have no connection waiting to be accepted, and return its port as
/// a [`RefusingPort`].
pub fn refuse(listener: TcpListener) -> RefusingPort {
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(false).unwrap();
    let client = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
    let (server, _) = listener.accept().unwrap();
    RefusingPort {
        port,
        _connection: [client, server],
    }
}

/// A process that is killed when this is dropped.
pub struct Spawned(Child);

impl Spawned {
    pub fn child(&mut self) -> &mut Child {
        &mut self.0
    }

    /// Returns the exit status, or `None` while the process runs.
    pub fn try_wait(&mut self) -> Option<ExitStatus> {
        self.0.try_wait().expect("polling the process failed")
    }

    /// Wait for the process to exit, and return its status. Panics if it does not exit within
    /// [`TIMEOUT`].
    pub fn wait(&mut self) -> ExitStatus {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Some(status) = self.try_wait() {
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "the process did not exit within {TIMEOUT:?}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Wait for the process to exit, and return its status, stdout and stderr. Both streams must
    /// be piped. Panics if the process does not exit within [`TIMEOUT`].
    pub fn wait_with_output(&mut self) -> (ExitStatus, String, String) {
        let stdout = read_to_end(self.0.stdout.take().expect("piped stdout"));
        let stderr = read_to_end(self.0.stderr.take().expect("piped stderr"));
        let status = self.wait();
        (status, stdout.join().unwrap(), stderr.join().unwrap())
    }
}

impl Drop for Spawned {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Read `stream` to its end on a thread.
fn read_to_end(mut stream: impl Read + Send + 'static) -> JoinHandle<String> {
    std::thread::spawn(move || {
        let mut text = String::new();
        stream.read_to_string(&mut text).unwrap();
        text
    })
}

/// Start `command` with stdin set to `Stdio::null()`, and stdout and stderr piped.
pub fn spawn_piped(mut command: Command) -> Spawned {
    command.stdin(Stdio::null());
    spawn_with_stdin(command)
}

/// Start `command` with stdin, stdout and stderr piped.
pub fn spawn_fully_piped(mut command: Command) -> Spawned {
    command.stdin(Stdio::piped());
    spawn_with_stdin(command)
}

/// Start `command`, which has its stdin configured, with stdout and stderr piped.
fn spawn_with_stdin(mut command: Command) -> Spawned {
    let child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to start the process");
    Spawned(child)
}

/// Start `command --debug=stdio <args>` with stdin and stdout piped and stderr set to `stderr`.
pub fn start_debuggee(mut command: Command, args: &[&str], stderr: Stdio) -> Spawned {
    command.arg("--debug=stdio").args(args).stderr(stderr);
    start_with_stdio_piped(command)
}

/// Start `command` with stdin and stdout piped.
pub(crate) fn start_with_stdio_piped(mut command: Command) -> Spawned {
    let child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("failed to start the debuggee");
    Spawned(child)
}

/// Wait until `spawned`, started with a `listen` configuration and stderr piped, listens, and
/// return it with the address it listens on.
pub fn listening(mut spawned: Spawned) -> (Spawned, SocketAddr) {
    let stderr = spawned.child().stderr.take().expect("piped stderr");
    let port = Lines::read(stderr).port_after(LISTENING);
    (spawned, SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
}

/// The p3 component under test, which `STARLING_WASM_COMPONENT` names. Panics if the variable is
/// unset, and otherwise as [`wasm_serve::component_for`] does.
pub fn wasm_component() -> PathBuf {
    assert!(
        std::env::var_os("STARLING_WASM_COMPONENT").is_some(),
        "STARLING_WASM_COMPONENT is not set. `just test-debugger-wasm` sets it."
    );
    wasm_serve::component_for(
        "STARLING_WASM_COMPONENT",
        "the wasm debugger tests",
        "just test-debugger-wasm",
    )
    .expect("the variable is set")
}

/// The relay component under test, or `None` to skip the relay tests. See
/// [`wasm_serve::component_for`].
pub fn dap_relay() -> Option<PathBuf> {
    wasm_serve::component_for(
        "STARLING_DAP_RELAY",
        "the relay tests",
        "just test-dap-relay",
    )
}

/// A `wasmtime run` command for `component` with `dir` preopened as `/`, and with the network,
/// name lookup and `wasi:http` enabled. Arguments added to it go to the component. The command
/// runs the component compiled ahead of time if compiling it succeeds.
pub fn wasmtime_run(component: &Path, dir: &Path) -> Command {
    wasmtime_run_with(component, dir, &[])
}

/// Like [`wasmtime_run`], but with the additional `wasmtime` options `options`.
pub fn wasmtime_run_with(component: &Path, dir: &Path, options: &[&str]) -> Command {
    let precompiled = wasm_serve::precompiled(component);
    let mut command = Command::new("wasmtime");
    command
        .arg("run")
        .args(wasm_serve::CODEGEN_FLAGS)
        .args(precompiled.is_some().then_some("--allow-precompiled"))
        .arg("-Shttp=y,inherit-network=y,allow-ip-name-lookup=y")
        .arg("--dir")
        .arg(format!("{}::/", dir.display()))
        .args(options)
        .arg(precompiled.as_deref().unwrap_or(component));
    command
}

/// The lines of a stream, read on a thread. Every line is also written to this process's stderr,
/// including the lines read after this is dropped.
pub struct Lines {
    lines: Receiver<String>,
    /// Every line taken from `lines` so far.
    read: Vec<String>,
}

impl Lines {
    pub fn read(stream: impl Read + Send + 'static) -> Self {
        let (tx, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stream).lines() {
                let Ok(line) = line else { return };
                eprintln!("{line}");
                let _ = tx.send(line);
            }
        });
        Self {
            lines,
            read: Vec::new(),
        }
    }

    /// Wait for the next line that starts with `prefix`, and return the rest of that line. Panics
    /// if no such line arrives within [`TIMEOUT`].
    pub fn after(&mut self, prefix: &str) -> String {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match self.lines.recv_timeout(remaining) {
                Ok(line) => {
                    let rest = line.strip_prefix(prefix).map(str::to_string);
                    self.read.push(line);
                    if let Some(rest) = rest {
                        return rest;
                    }
                }
                Err(error) => panic!(
                    "no line starting with `{prefix}` ({error}): {:?}",
                    self.read
                ),
            }
        }
    }

    /// Wait for the next line that starts with `prefix`, and return the port number that follows
    /// it.
    pub fn port_after(&mut self, prefix: &str) -> u16 {
        self.after(prefix).parse().expect("a port number")
    }

    /// Wait until the stream ends, and return every line read from it. Panics if it does not end
    /// within [`TIMEOUT`].
    pub fn until_end(mut self) -> Vec<String> {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match self.lines.recv_timeout(remaining) {
                Ok(line) => self.read.push(line),
                Err(RecvTimeoutError::Disconnected) => return self.read,
                Err(RecvTimeoutError::Timeout) => {
                    panic!("the stream stayed open for {TIMEOUT:?}: {:?}", self.read)
                }
            }
        }
    }
}
