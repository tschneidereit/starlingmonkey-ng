// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! CLI argument parsing for the StarlingMonkey runtime, and the runtime
//! settings derived from it.

use std::{
    cell::Cell,
    env,
    path::{Path, PathBuf},
    time::Duration,
};

use clap::Parser;

/// StarlingMonkey runtime configuration.
#[derive(Parser, Debug, Clone)]
#[command(name = "starling", about = "StarlingMonkey JS runtime")]
pub struct RuntimeConfig {
    /// Path to the content script to execute.
    #[arg(default_value = "./index.js")]
    pub script_path: String,

    /// The arguments after the script path, which the script receives in `process.argv` with
    /// `--node-compat`.
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub script_args: Vec<String>,

    /// Evaluate inline script instead of a file.
    #[arg(short = 'e', long = "eval")]
    pub eval_script: Option<String>,

    /// Evaluate inline script instead of a file, and with `--node-compat`, print its completion
    /// value when the process exits. Parsing moves it to `eval_script` and sets `print_eval`.
    /// Without a script, `-p` prints the completion value of the `-e` script, and `-pe` is
    /// `-p -e`.
    #[arg(
        short = 'p',
        long = "print",
        num_args = 0..=1,
        default_missing_value = "",
        value_name = "SCRIPT",
        help = "As -e, and with --node-compat print the result at exit. Without a script, print the result of the -e script"
    )]
    pub print_script: Option<String>,

    /// Whether `eval_script` came from `-p`.
    #[arg(skip)]
    pub print_eval: bool,

    /// Path to an initialization script (runs in the default global, as a
    /// classic script, before the content script; must complete synchronously).
    #[arg(short = 'i', long = "initializer-script")]
    pub initializer_script_path: Option<String>,

    /// No effect.
    #[arg(short = 'v', long = "verbose")]
    pub verbose: bool,

    /// Debug the content script over the Debug Adapter Protocol.
    ///
    /// The forms are `stdio`, `listen:[<addr>:]<port>[,wait]` and
    /// `connect:<host>:<port>[,timeout=<ms>]`. An IPv6 address can be written with or without
    /// brackets, as in `listen:[::1]:9229`. `stdio` makes the process a DAP adapter on stdin and
    /// stdout. `listen` binds `127.0.0.1` unless an address is given, and `,wait` holds the content
    /// script until a client has attached and sent `configurationDone`. A client that disconnects
    /// before that doesn't release it, and the next client can attach. `connect` dials the client
    /// with a timeout of 1000 ms by default. `timeout=0` means no limit. `stdio` and `connect`
    /// hold the content script until the client sends `configurationDone`.
    #[arg(short = 'd', long = "debug", value_name = "TRANSPORT")]
    pub debug: Option<DebugConfig>,

    /// Record the JavaScript stack each promise and async call was created on, and show it as
    /// async parent frames in `Error.stack`.
    ///
    /// Off by default, since it captures a stack for every promise. Always on for globals that have a debugger attached.
    #[arg(long = "async-stacks")]
    pub async_stacks: bool,

    /// Use classic (non-module) script mode.
    #[arg(long = "legacy-script")]
    pub legacy_script: bool,

    /// Enable Node.js compatibility: the `node:` builtin modules, the Node globals (`process`,
    /// `Buffer`, `global`, `setImmediate`, `clearImmediate`), CommonJS modules, and the `node`
    /// condition in package `exports` resolution.
    #[arg(long = "node-compat")]
    pub node_compat: bool,

    /// Accept Node.js runtime flags, such as `--expose-gc` or `--no-warnings`, before the script
    /// path. Options of this runtime keep their meaning, and every other option before the script
    /// path is a Node.js flag, written as `--name` or `--name=value`. The flags appear in
    /// `process.execArgv`. See `docs/node-compat.md` for the flags that take effect, and for those
    /// that are rejected.
    #[arg(long = "allow-node-runtime-flags", requires = "node_compat")]
    pub allow_node_runtime_flags: bool,

    /// The Node.js runtime flags `--allow-node-runtime-flags` accepted, as given.
    #[arg(skip)]
    pub node_runtime_flags: Vec<String>,

    /// Let synchronous APIs block on host I/O, such as reading a file, while serving requests.
    /// Blocking stalls every request the instance serves concurrently, so this is off by default,
    /// and such calls throw instead.
    #[arg(long = "allow-blocking-host-io")]
    pub allow_blocking_host_io: bool,

    /// With `--node-compat`, let `http.Server.listen()` in a script run as a command accept HTTP
    /// connections on a TCP port, through `net.Server`. Without it, `listen()` emits
    /// `ERR_SERVE_MODE_REQUIRED` there. Has no effect with `--serve`.
    #[arg(long = "node-http-listen")]
    pub node_http_listen: bool,

    /// Enable WPT (Web Platform Tests) mode.
    #[arg(long = "wpt-mode")]
    pub wpt_mode: bool,

    /// Enforce the browser-security Fetch constraints (forbidden
    /// request/response headers and methods, no-CORS safelisting, origin/mode
    /// enforcement), and coarsen the HR-Time clocks, such as `performance.now()`,
    /// to 100 microseconds. Defaults to off except in `--wpt-mode`, which needs the
    /// browser-observable behavior.
    /// Pass `=true`/`=false` to override either default.
    #[arg(
        long = "web-security-restrictions",
        num_args = 0..=1,
        default_missing_value = "true"
    )]
    pub web_security_restrictions: Option<bool>,

    /// Override the location URL for initialization.
    #[arg(long = "init-location")]
    pub init_location: Option<String>,

    /// No effect.
    #[arg(long = "strip-path-prefix")]
    pub path_prefix: Option<String>,

    /// Serve incoming HTTP requests on this TCP port (native), dispatching each as a `fetch` event
    /// to the handler the script registered with `addEventListener("fetch", …)`. The script runs
    /// once to register handlers; the runtime then stays alive to handle requests.
    #[arg(long = "serve")]
    pub serve: Option<u16>,

    /// Handle each served request in its own global, re-evaluating the content script for it, so
    /// nothing a request leaves behind is visible to the next one.
    ///
    /// Off by default, since the increased isolation comes at a steep cost: besides requiring
    /// reinitialization of the entire global, including evaluating its top-level script again,
    /// it also doesn't support parallelization of requests at all. (Though that part might
    /// change eventually.) Mainly useful to run test suites.
    ///
    /// Native only: on wasm, the host runtime determines concurrency.
    #[cfg(not(target_arch = "wasm32"))]
    #[arg(long = "serve-isolated")]
    pub serve_isolated: bool,

    /// Give up on a served request whose `respondWith` has not settled after this many seconds and
    /// answer it with a 500.
    ///
    /// No limit by default, except in `--wpt-mode`, where it's 120 seconds. Fractions such as
    /// `0.25` are accepted. `0` means no limit.
    #[arg(long = "dispatch-timeout", value_name = "SECONDS", value_parser = parse_seconds)]
    pub dispatch_timeout: Option<Duration>,

    /// Give up on a served request's response body after this many seconds, counted from its
    /// headers going out, and truncate it visibly (no terminating chunk natively, error trailers
    /// on wasm) so the client sees an incomplete body rather than a complete-looking one.
    ///
    /// Natively this covers the write to the client, bounding a handler that never finishes its
    /// body and a peer too slow to accept one alike; on wasm it covers handing the body to the
    /// host, which buffers it, so a slow peer is the host's to bound.
    ///
    /// No limit by default, except in `--wpt-mode`, where it's 120 seconds. Fractions such as
    /// `0.25` are accepted. `0` means no limit.
    #[arg(long = "response-body-timeout", value_name = "SECONDS", value_parser = parse_seconds)]
    pub response_body_timeout: Option<Duration>,

    /// Stop waiting for the promises a served request passed to `FetchEvent#waitUntil` after this
    /// many seconds, counted from the response being fully sent. With `--node-compat`, all work left
    /// after the responses, including open sockets, ends once no request was in progress for this
    /// many seconds.
    ///
    /// No limit by default, except in `--wpt-mode`, where it's 120 seconds. Fractions such as
    /// `0.25` are accepted. `0` means no limit.
    #[arg(long = "waituntil-timeout", value_name = "SECONDS", value_parser = parse_seconds)]
    pub waituntil_timeout: Option<Duration>,

    /// Bound everything a served request runs, dispatch through `waitUntil` work, by this many
    /// seconds of wall clock, however the per-phase timeouts divide it. Each phase runs under the
    /// smaller of its own timeout and what is left of this one, so a phase timeout longer than it
    /// is rejected. With `--node-compat`, the work left after the response isn't bounded.
    ///
    /// No limit by default (also in `--wpt-mode`, whose per-phase defaults already bound a run).
    /// Fractions such as `0.25` are accepted. `0` means no limit.
    #[arg(long = "end-to-end-timeout", value_name = "SECONDS", value_parser = parse_seconds)]
    pub end_to_end_timeout: Option<Duration>,

    /// With `--node-compat`, how many seconds the timers a served request leaves behind keep a wasm
    /// instance alive, in total per request, if nothing else does. This includes timers that such
    /// timers start. Only referenced timers of `setTimeout` keep an instance alive, and those of
    /// `setInterval` don't. Afterwards, the timers wait until something else keeps the instance alive,
    /// such as another request.
    ///
    /// The default is 0.2. Fractions are accepted. `0` means no limit. Wasm only.
    #[cfg(target_arch = "wasm32")]
    #[arg(long = "timers-timeout", value_name = "SECONDS", value_parser = parse_seconds)]
    pub timers_timeout: Option<Duration>,

    /// The nesting depth of recursion at which JavaScript and recursive builtins, such as
    /// `util.inspect`, throw a stack overflow error. wasm code can't check its native stack, so
    /// this depth bounds recursion on wasm instead. The default is 350, for wasmtime's default
    /// native stack of 512 KiB (`-W max-wasm-stack`). Keep the depth at most 350 for each 512 KiB
    /// of native stack. A depth above that lets deep values exhaust the native stack, which traps
    /// and ends the instance.
    ///
    /// At least 2. Wasm only: natively, the thread's stack size bounds recursion.
    #[cfg(target_arch = "wasm32")]
    #[arg(long = "recursion-limit", value_name = "DEPTH", value_parser = parse_recursion_limit)]
    pub recursion_limit: Option<u32>,

    /// Limits applied for native builds. On Wasm, `wasi:http` enforces equivalents.
    #[cfg(not(target_arch = "wasm32"))]
    #[command(flatten)]
    pub serve_limits: ServeLimits,

    /// Pre-initialize the runtime for a Wizer snapshot. The runtime then records where each piece
    /// of asynchronous work is created, for reporting work still pending when the snapshot is
    /// taken (see [`EventLoop::ensure_idle_for_snapshot`](crate::event_loop::EventLoop::ensure_idle_for_snapshot)).
    #[arg(skip)]
    pub pre_initialize: bool,

    /// Define `SharedArrayBuffer` and `Atomics` on every global, and let `Atomics.wait` block,
    /// without cross-origin isolation. `--node-compat` implies it.
    #[arg(skip)]
    pub shared_memory: bool,
}

impl RuntimeConfig {
    /// Whether to use ES module mode (the default, unless --legacy-script).
    pub fn module_mode(&self) -> bool {
        !self.legacy_script
    }

    /// Whether shared memory is enabled: with [`shared_memory`](Self::shared_memory), and with
    /// `--node-compat`.
    pub fn shared_memory_enabled(&self) -> bool {
        self.shared_memory || self.node_compat
    }

    /// The effective request-restrictions setting: an explicit
    /// `--web-security-restrictions[=bool]` wins, otherwise restrictions are
    /// on in WPT mode and off everywhere else.
    pub fn web_security_restrictions(&self) -> bool {
        self.web_security_restrictions.unwrap_or(self.wpt_mode)
    }

    /// The effective `--dispatch-timeout`, or `None` for no limit.
    pub fn dispatch_timeout(&self) -> Option<Duration> {
        serve_timeout(self.dispatch_timeout, self.wpt_mode)
    }

    /// The effective `--response-body-timeout`, or `None` for no limit.
    pub fn response_body_timeout(&self) -> Option<Duration> {
        serve_timeout(self.response_body_timeout, self.wpt_mode)
    }

    /// The effective `--waituntil-timeout`, or `None` for no limit.
    pub fn waituntil_timeout(&self) -> Option<Duration> {
        serve_timeout(self.waituntil_timeout, self.wpt_mode)
    }

    /// The effective `--timers-timeout`, or `None` for no limit.
    #[cfg(target_arch = "wasm32")]
    pub fn timers_timeout(&self) -> Option<Duration> {
        serve_timeout(
            self.timers_timeout.or(Some(DEFAULT_TIMERS_TIMEOUT)),
            self.wpt_mode,
        )
    }

    /// The effective `--end-to-end-timeout`, or `None` for no limit. Never defaulted by
    /// `--wpt-mode`: the per-phase defaults already bound a WPT run.
    pub fn end_to_end_timeout(&self) -> Option<Duration> {
        serve_timeout(self.end_to_end_timeout, false)
    }

    /// Reject a phase timeout longer than `--end-to-end-timeout`, which could never run its full
    /// window. Only explicit values are compared: the WPT-mode phase defaults are not a user
    /// mistake under a shorter explicit deadline, and `0` on either side means "no bound of its
    /// own", which the deadline caps as a matter of course.
    pub fn validate_serve_timeouts(&self) -> Result<(), String> {
        let Some(end_to_end) = self.end_to_end_timeout.filter(|t| !t.is_zero()) else {
            return Ok(());
        };
        for (flag, timeout) in [
            ("--dispatch-timeout", self.dispatch_timeout),
            ("--response-body-timeout", self.response_body_timeout),
            ("--waituntil-timeout", self.waituntil_timeout),
        ] {
            if let Some(timeout) = timeout.filter(|t| !t.is_zero() && *t > end_to_end) {
                return Err(format!(
                    "{flag} {} exceeds --end-to-end-timeout {}: a phase cannot run longer than \
                     the whole request",
                    timeout.as_secs_f64(),
                    end_to_end.as_secs_f64(),
                ));
            }
        }
        Ok(())
    }

    /// The base directory for resolving module imports.
    ///
    /// For `--eval` scripts this is the current working directory. Otherwise,
    /// it is the directory containing the content script.
    pub fn base_path(&self) -> PathBuf {
        if self.eval_script.is_some() {
            return env::current_dir().unwrap_or_default();
        }
        let path = Path::new(&self.script_path);
        let abs = if path.is_absolute() {
            path.to_path_buf()
        } else {
            env::current_dir().unwrap_or_default().join(path)
        };
        match abs.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
            // A filesystem root has no parent; resolve relative to it directly.
            _ => abs,
        }
    }

    /// Parse from an argument string (e.g., from STARLINGMONKEY_CONFIG env var).
    ///
    /// Splits the string on whitespace, respecting single/double quotes.
    pub fn from_arg_string(args: &str) -> Result<Self, clap::Error> {
        Self::from_args(split_args(args)?)
    }

    /// Parse from WASI CLI arguments (as provided by the host).
    ///
    /// If `--node-compat` comes before the script path, everything after the script path is a
    /// script argument. With `--allow-node-runtime-flags`, the options before the script path that
    /// aren't options of this runtime become [`node_runtime_flags`](Self::node_runtime_flags)
    /// instead of usage errors.
    pub fn from_args(args: impl IntoIterator<Item = String>) -> Result<Self, clap::Error> {
        let (args, node_flags) = prepare_args(args.into_iter().collect());
        let matches = <Self as clap::CommandFactory>::command().try_get_matches_from(args)?;
        let mut config = <Self as clap::FromArgMatches>::from_arg_matches(&matches)?;
        config.node_runtime_flags = node_flags;
        if let Some(script) = config.print_script.take() {
            config.print_eval = true;
            match config.eval_script {
                None => config.eval_script = Some(script),
                Some(_) if script.is_empty() => {}
                Some(_) => {
                    return Err(clap::Error::raw(
                        clap::error::ErrorKind::ArgumentConflict,
                        "`-p` with a script can't be combined with `-e`",
                    ))
                }
            }
        }
        // With `-e` or `-p`, every positional argument is a script argument.
        if config.eval_script.is_some()
            && matches.value_source("script_path") == Some(clap::parser::ValueSource::CommandLine)
        {
            let first = std::mem::replace(&mut config.script_path, "./index.js".into());
            config.script_args.insert(0, first);
        }
        Ok(config)
    }

    /// Parse from the STARLINGMONKEY_CONFIG environment variable.
    pub fn from_env() -> Result<Self, clap::Error> {
        match std::env::var("STARLINGMONKEY_CONFIG") {
            Ok(config) => Self::from_arg_string(&config),
            Err(_) => Self::try_parse_from(["starling"]),
        }
    }
}

/// How a debug session reaches its DAP client, from `--debug`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DebugConfig {
    /// The byte stream the session speaks DAP over.
    pub transport: DebugTransport,
}

/// A byte stream a debug session speaks DAP over.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DebugTransport {
    /// The process's stdin and stdout.
    Stdio,
    /// A TCP listener. With `wait`, the content script is held until a client has attached and
    /// sent `configurationDone`.
    Listen {
        addr: std::net::IpAddr,
        port: u16,
        wait: bool,
    },
    /// A TCP connection the process opens to a waiting client. The script is always held until
    /// the client sends `configurationDone`. `timeout` bounds the connection attempt, and `None`
    /// means no limit.
    Connect {
        /// A host name or an IP address. An IPv6 address has no brackets.
        host: String,
        port: u16,
        timeout: Option<std::time::Duration>,
    },
}

/// The `connect` timeout when `--debug` gives none.
pub const DEFAULT_DEBUG_CONNECT_TIMEOUT: std::time::Duration =
    std::time::Duration::from_millis(1000);

impl std::str::FromStr for DebugConfig {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if cfg!(all(target_arch = "wasm32", target_env = "p2")) {
            return Err("debugging is not supported on wasm32-wasip2".to_string());
        }
        let (transport, options) = match s.split_once(',') {
            Some((transport, options)) => (transport, Some(options)),
            None => (s, None),
        };
        let mut transport = if transport == "stdio" {
            DebugTransport::Stdio
        } else if let Some(rest) = transport.strip_prefix("listen:") {
            let (addr, port) = match rest.rsplit_once(':') {
                Some((addr, port)) => (
                    unbracket(addr)
                        .parse()
                        .map_err(|_| format!("invalid debug listen address `{addr}`"))?,
                    port,
                ),
                None => (std::net::Ipv4Addr::LOCALHOST.into(), rest),
            };
            let port =
                parse_port(port).ok_or_else(|| format!("invalid debug listen port `{port}`"))?;
            DebugTransport::Listen {
                addr,
                port,
                wait: false,
            }
        } else if let Some(rest) = transport.strip_prefix("connect:") {
            let (host, port) = rest
                .rsplit_once(':')
                .filter(|(host, _)| !host.is_empty())
                .ok_or_else(|| {
                    format!("expected `connect:<host>:<port>`, found `connect:{rest}`")
                })?;
            let port = parse_port(port)
                .filter(|&port| port != 0)
                .ok_or_else(|| format!("invalid debug connect port `{port}`"))?;
            let host = unbracket(host);
            if host.contains(':') && host.parse::<std::net::Ipv6Addr>().is_err() {
                return Err(format!("invalid debug connect host `{host}`"));
            }
            DebugTransport::Connect {
                host: host.to_owned(),
                port,
                timeout: Some(DEFAULT_DEBUG_CONNECT_TIMEOUT),
            }
        } else {
            return Err(format!(
                "unknown debug transport `{transport}`, expected `stdio`, \
                 `listen:[<addr>:]<port>` or `connect:<host>:<port>`"
            ));
        };
        for option in options.into_iter().flat_map(|o| o.split(',')) {
            match (&mut transport, option) {
                (DebugTransport::Listen { wait, .. }, "wait") => *wait = true,
                (DebugTransport::Connect { timeout, .. }, _) if option.starts_with("timeout=") => {
                    let ms = &option["timeout=".len()..];
                    let ms = ms
                        .parse::<u64>()
                        .map_err(|_| format!("invalid debug connect timeout `{ms}`"))?;
                    *timeout = (ms > 0).then(|| std::time::Duration::from_millis(ms));
                }
                _ => {
                    let name = match transport {
                        DebugTransport::Stdio => "stdio",
                        DebugTransport::Listen { .. } => "listen",
                        DebugTransport::Connect { .. } => "connect",
                    };
                    return Err(format!("unknown debug option `{option}` for `{name}`"));
                }
            }
        }
        Ok(Self { transport })
    }
}

/// Returns the port that `port` names, which must be ASCII digits whose value fits a `u16`.
fn parse_port(port: &str) -> Option<u16> {
    if port.is_empty() || !port.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    port.parse().ok()
}

/// Returns `host` without the brackets around it, if it is bracketed as in `[::1]`.
fn unbracket(host: &str) -> &str {
    host.strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host)
}

/// A byte count on the command line, written with a unit (`512MiB`, `64KiB`, `1MB`) or as a plain
/// number of bytes.
///
/// Exists so the limits below read as sizes rather than as seven-digit numbers, in `--help` as
/// well as on the command line: clap renders a default with [`Display`](std::fmt::Display) and
/// reads a value with [`FromStr`](std::str::FromStr), and requires the two to round-trip.
/// [`Display`](std::fmt::Display) therefore only uses a unit that divides the count exactly, and
/// [`FromStr`](std::str::FromStr) takes no fractions: every size prints as a value that parses
/// back to the same number of bytes.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ByteSize(u64);

#[cfg(not(target_arch = "wasm32"))]
impl ByteSize {
    pub const fn new(bytes: u64) -> Self {
        Self(bytes)
    }

    pub const fn kib(kib: u64) -> Self {
        Self(kib * 1024)
    }

    pub const fn mib(mib: u64) -> Self {
        Self(mib * 1024 * 1024)
    }

    pub const fn gib(gib: u64) -> Self {
        Self(gib * 1024 * 1024 * 1024)
    }

    /// The count itself, for the comparisons the server makes against it.
    pub const fn bytes(self) -> u64 {
        self.0
    }
}

/// The units [`Display`](std::fmt::Display) may print, largest first, and the spellings
/// [`FromStr`](std::str::FromStr) accepts for each. A bare `K`/`M`/`G` is binary, as it is in
/// `ls -h` and friends; the decimal spellings mean their decimal multiples.
#[cfg(not(target_arch = "wasm32"))]
const BINARY_UNITS: [(&str, u64); 3] = [("GiB", 1 << 30), ("MiB", 1 << 20), ("KiB", 1 << 10)];

#[cfg(not(target_arch = "wasm32"))]
impl std::fmt::Display for ByteSize {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (unit, multiple) in BINARY_UNITS {
            if self.0 >= multiple && self.0.is_multiple_of(multiple) {
                return write!(f, "{}{unit}", self.0 / multiple);
            }
        }
        write!(f, "{}B", self.0)
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl std::str::FromStr for ByteSize {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let value = value.trim();
        let digits = value
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(value.len());
        let (count, unit) = value.split_at(digits);
        // Both failures name the whole value rather than the fragment they tripped on: split
        // apart, `1.5MiB` reports a unit of `.5MiB`, which describes the parse rather than the
        // mistake.
        let malformed = || {
            format!("{value:?} is not a byte size (try 512MiB, 64KiB, 1MB, or a plain byte count)")
        };
        let count: u64 = count.parse().map_err(|_| malformed())?;
        let multiple = match unit.trim().to_ascii_lowercase().as_str() {
            "" | "b" => 1,
            "k" | "kib" => 1 << 10,
            "m" | "mib" => 1 << 20,
            "g" | "gib" => 1 << 30,
            "kb" => 1_000,
            "mb" => 1_000_000,
            "gb" => 1_000_000_000,
            _ => return Err(malformed()),
        };
        count
            .checked_mul(multiple)
            .map(Self)
            .ok_or_else(|| format!("{value:?} is more than {} bytes", u64::MAX))
    }
}

/// The limits the native server enforces when processing incoming requests.
/// Flattened into [`RuntimeConfig`], so each is its own top-level CLI option.
///
/// Native only, since on Wasm the host parses the request and enforces similar bounds.
#[cfg(not(target_arch = "wasm32"))]
#[derive(clap::Args, Debug, Clone, Copy)]
pub struct ServeLimits {
    /// The maximum number of bytes the server will read from the client's connection at once.
    /// Note that this also limits the size of the request head, which needs to be read all at once.
    /// Values below 8KiB are rejected, since that is the smallest read buffer the HTTP/1.1
    /// implementation accepts.
    // Note: the default is the same Hyper uses.
    #[arg(long = "max-connection-buffer-size", value_name = "BYTES", default_value_t = ByteSize::new(8192 + 4096 * 100)
    )]
    pub max_connection_buffer_size: ByteSize,

    /// Cap a served request at this many header fields. More is answered with a `431`.
    #[arg(
        long = "max-request-headers",
        value_name = "COUNT",
        default_value_t = 128
    )]
    pub max_request_headers: usize,

    /// Cap a served request's body at this many bytes. A larger `Content-Length` is refused with a
    /// `413` before the handler runs. A chunked body that grows past this limit fails mid-stream,
    /// since its length is not known ahead of time.
    #[arg(long = "max-request-body-bytes", value_name = "BYTES", default_value_t = ByteSize::mib(512)
    )]
    pub max_request_body_bytes: ByteSize,

    /// If, once a request is fully processed, the request's body hasn't been fully read, it needs
    /// to be drained before the connection can accept the next request. This option sets how many
    /// bytes are read at most before giving up and closing the connection instead.
    #[arg(long = "max-body-drain-bytes", value_name = "BYTES", default_value_t = ByteSize::kib(256)
    )]
    pub max_body_drain_bytes: ByteSize,

    /// Serve at most this many connections at once, keeping additional ones in the accept backlog
    /// until a slot frees up. Ignored when `--serve-isolated` is passed.
    #[arg(long = "max-connections", value_name = "COUNT", default_value_t = 1024)]
    pub max_connections: usize,

    /// Give up after this many seconds on a client that has stopped sending: on the request head,
    /// which closes the connection, and on each subsequent read of the body off the connection.
    /// Waiting for the handler to consume what has already been read does not count against it,
    /// but waiting for a handler that never reads its body does — past it the rest of the body is
    /// drained rather than delivered.
    ///
    /// Fractions such as `0.25` are accepted. `0` means no limit.
    #[arg(
        long = "request-read-timeout",
        value_name = "SECONDS",
        value_parser = parse_seconds,
        default_value = "30"
    )]
    pub request_read_timeout: Duration,

    /// Close a kept-alive connection that has sat idle for this many seconds without the next
    /// request's first byte. Expiring closes it quietly rather than answering a 408: between
    /// requests, silence is a client that is done with the connection.
    ///
    /// Fractions such as `0.25` are accepted. `0` means no limit.
    #[arg(
        long = "keepalive-timeout",
        value_name = "SECONDS",
        value_parser = parse_seconds,
        default_value = "30"
    )]
    pub keepalive_timeout: Duration,
}

#[cfg(not(target_arch = "wasm32"))]
impl ServeLimits {
    /// The effective `--request-read-timeout`, or `None` for no limit.
    pub fn request_read_timeout(&self) -> Option<Duration> {
        let timeout = self.request_read_timeout;
        (!timeout.is_zero()).then_some(timeout)
    }

    /// The effective `--keepalive-timeout`, or `None` for no limit.
    pub fn keepalive_timeout(&self) -> Option<Duration> {
        let timeout = self.keepalive_timeout;
        (!timeout.is_zero()).then_some(timeout)
    }

    /// Reject a size or count limit of zero for all limits except `--max-body-drain-bytes`, and a
    /// request headers cap below the smallest read buffer the HTTP/1.1 implementation accepts.
    pub fn validate(&self) -> Result<(), String> {
        for (flag, value) in [
            (
                "--max-connection-buffer-size",
                self.max_connection_buffer_size.bytes(),
            ),
            ("--max-request-headers", self.max_request_headers as u64),
            (
                "--max-request-body-bytes",
                self.max_request_body_bytes.bytes(),
            ),
            ("--max-connections", self.max_connections as u64),
        ] {
            if value == 0 {
                return Err(format!("Invalid value `0` for {flag}"));
            }
        }
        if self.max_connection_buffer_size.bytes() < MIN_REQUEST_HEAD_BYTES {
            return Err(format!(
                "Invalid value `{}` for --max-connection-buffer-size: must be at least \
                 {MIN_REQUEST_HEAD_BYTES} bytes",
                self.max_connection_buffer_size,
            ));
        }
        Ok(())
    }
}

/// The smallest `--max-connection-buffer-size` the server accepts, matching the minimum read buffer
/// its HTTP/1.1 implementation allows.
#[cfg(not(target_arch = "wasm32"))]
pub const MIN_REQUEST_HEAD_BYTES: u64 = 8 * 1024;

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self::try_parse_from(["starling"]).unwrap()
    }
}

// ---------------------------------------------------------------------------
// Request restrictions — runtime state
// ---------------------------------------------------------------------------
//
// Several Fetch constraints are browser-security policies (forbidden request
// and response headers, forbidden methods, no-CORS header/method safelisting,
// origin/mode enforcement) rather than HTTP correctness rules. In non-browser
// contexts these policies are usually unwanted, so they're disabled by default.

js::instance_local! {
    static WEB_SECURITY_RESTRICTIONS: Cell<bool> = const { Cell::new(false) };
}

/// Enable or disable enforcement of the browser-security Fetch constraints and the coarsening of
/// the HR-Time clocks. `Runtime::init` sets this from the [`RuntimeConfig`], embedders can override
/// it at any point after.
pub fn set_web_security_restrictions(enabled: bool) {
    WEB_SECURITY_RESTRICTIONS.with(|cell| cell.set(enabled));
}

/// Whether the browser-security Fetch constraints are currently enforced. While they are, the
/// HR-Time clocks are coarsened too.
#[inline]
pub fn web_security_restrictions() -> bool {
    WEB_SECURITY_RESTRICTIONS.with(|cell| cell.get())
}

/// How long a serve-mode timeout given as `--…-timeout SECONDS` runs for: the value if it was
/// given, otherwise [`WPT_SERVE_TIMEOUT`] in WPT mode and no limit everywhere else. An explicit
/// `0` is how a WPT run asks for no limit.
fn serve_timeout(timeout: Option<Duration>, wpt_mode: bool) -> Option<Duration> {
    match timeout {
        Some(timeout) if timeout.is_zero() => None,
        Some(timeout) => Some(timeout),
        None if wpt_mode => Some(WPT_SERVE_TIMEOUT),
        None => None,
    }
}

/// The serve-mode timeout WPT runs use. Well above the harness's own per-test limit, so a test that
/// is merely slow still reports a result and only a genuinely stuck one is cut off.
const WPT_SERVE_TIMEOUT: Duration = Duration::from_secs(120);

/// The default of `--timers-timeout`.
#[cfg(target_arch = "wasm32")]
const DEFAULT_TIMERS_TIMEOUT: Duration = Duration::from_millis(200);

/// Parse a serve-mode timeout given in seconds, whole (`30`) or fractional (`0.25`). Negative,
/// non-finite and out-of-range values are refused.
fn parse_seconds(value: &str) -> Result<Duration, String> {
    value
        .trim()
        .parse::<f64>()
        .ok()
        .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
        .ok_or_else(|| format!("{value:?} is not a number of seconds (try 30 or 0.25)"))
}

/// Parse a `--recursion-limit` depth. SpiderMonkey counts each recursion check's own level
/// against the limit, so with a limit of 0 or 1 no check passes, and setting up the globals fails.
#[cfg(any(target_arch = "wasm32", test))]
fn parse_recursion_limit(value: &str) -> Result<u32, String> {
    match value.trim().parse::<u32>() {
        Ok(depth) if depth >= 2 => Ok(depth),
        _ => Err(format!("{value:?} is not a depth of at least 2")),
    }
}

/// The index in `args`, the program name followed by the command line, of the first argument that
/// is neither an option nor an option's value: the script path, a script argument if `-e` or `-p`
/// is given, or `--`. If there is none, the length of `args`.
///
/// Every other argument that starts with `-` counts as an option, also if [`RuntimeConfig`] doesn't
/// have it.
pub fn script_index(args: &[String]) -> usize {
    OptionTable::new().script_index(args)
}

/// Prepare `args`, the program name followed by the command line, for `clap`. Returns the prepared
/// arguments and the Node.js runtime flags in their order.
///
/// Only the options before [`script_index`] are changed: `-pe` and `-ep` become `-p -e`, as Node.js
/// reads them. If `--allow-node-runtime-flags` is one of the options, those that [`RuntimeConfig`]
/// doesn't have are split out as Node.js flags. A Node.js flag's value therefore has to be given
/// with `=`. If `--node-compat` is one of the options, everything after the script path is a script
/// argument, as in Node.js. Otherwise, options are also accepted after the script path.
fn prepare_args(args: Vec<String>) -> (Vec<String>, Vec<String>) {
    let table = OptionTable::new();
    let script = table.script_index(&args);
    let (options, script_and_args) = args.split_at(script);
    let has = |name: &str| options.iter().any(|option| option == name);
    let allow_node_flags = has("--allow-node-runtime-flags");

    let mut prepared = Vec::with_capacity(args.len() + 2);
    let mut node_flags = Vec::new();
    prepared.extend(options.first().cloned());
    let mut rest = options.get(1..).unwrap_or_default();
    while let Some(option) = rest.first() {
        let (with_value, after) = rest.split_at(table.span(rest));
        rest = after;
        if is_print_eval(option) {
            prepared.extend(["-p".to_string(), "-e".to_string()]);
            prepared.extend_from_slice(&with_value[1..]);
        } else if allow_node_flags && table.value_of(option).is_none() {
            node_flags.push(option.clone());
        } else {
            prepared.extend_from_slice(with_value);
        }
    }
    if has("--node-compat") && script_and_args.first().is_some_and(|arg| arg != "--") {
        prepared.push("--".to_string());
    }
    prepared.extend_from_slice(script_and_args);
    (prepared, node_flags)
}

/// Whether `arg` is `-pe` or `-ep`.
fn is_print_eval(arg: &str) -> bool {
    arg == "-pe" || arg == "-ep"
}

/// How an option of this runtime gets its value.
enum OptionValue {
    /// From the next argument.
    Required,
    /// From the next argument, if it isn't an option.
    Optional,
    /// From the argument itself, or the option takes none.
    Given,
}

/// The options of [`RuntimeConfig`].
struct OptionTable(clap::Command);

impl OptionTable {
    fn new() -> Self {
        let mut command = <RuntimeConfig as clap::CommandFactory>::command();
        command.build();
        Self(command)
    }

    /// How the option `arg` gets its value. For a cluster of short options, such as `-ve`, this is
    /// how the first of them that takes a value gets it. `None` if [`RuntimeConfig`] doesn't have
    /// the option, or one of the cluster.
    fn value_of(&self, arg: &str) -> Option<OptionValue> {
        if is_print_eval(arg) {
            return Some(OptionValue::Required);
        }
        let takes = |option: &clap::Arg| match option.get_num_args() {
            Some(range) if range.min_values() > 0 => OptionValue::Required,
            Some(range) if range.max_values() > 0 => OptionValue::Optional,
            _ => OptionValue::Given,
        };
        if let Some(long) = arg.strip_prefix("--") {
            let (name, value) = match long.split_once('=') {
                Some((name, value)) => (name, Some(value)),
                None => (long, None),
            };
            let option = self
                .0
                .get_arguments()
                .find(|option| option.get_long() == Some(name))?;
            return Some(match value {
                Some(_) => OptionValue::Given,
                None => takes(option),
            });
        }
        let mut cluster = arg.strip_prefix('-')?.chars();
        while let Some(short) = cluster.next() {
            let option = self
                .0
                .get_arguments()
                .find(|option| option.get_short() == Some(short))?;
            match takes(option) {
                OptionValue::Given => {}
                // The rest of the cluster is the value, as in `-e1`.
                _ if !cluster.as_str().is_empty() => return Some(OptionValue::Given),
                value => return Some(value),
            }
        }
        Some(OptionValue::Given)
    }

    /// The number of arguments the option at the start of `args` takes up, including its value.
    fn span(&self, args: &[String]) -> usize {
        let has_value = match args.first().and_then(|option| self.value_of(option)) {
            Some(OptionValue::Required) => args.len() > 1,
            Some(OptionValue::Optional) => args.get(1).is_some_and(|next| !next.starts_with('-')),
            Some(OptionValue::Given) | None => false,
        };
        1 + usize::from(has_value)
    }

    /// See [`script_index`].
    fn script_index(&self, args: &[String]) -> usize {
        let mut index = 1.min(args.len());
        while args
            .get(index)
            .is_some_and(|arg| arg.starts_with('-') && arg != "-" && arg != "--")
        {
            index += self.span(&args[index..]);
        }
        index
    }
}

/// Split an argument string into individual arguments, respecting quotes.
fn split_args(s: &str) -> Result<Vec<String>, clap::Error> {
    let mut args = vec!["starling".into()];
    args.extend(shlex::split(s).ok_or(clap::Error::raw(
        clap::error::ErrorKind::InvalidValue,
        "Failed to parse arguments",
    ))?);
    Ok(args)
}

// Nothing platform-specific in these tests, so skip them on wasm32.
#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    #[test]
    fn test_default_config() {
        let config = RuntimeConfig::default();
        assert_eq!(config.script_path, "./index.js");
        assert!(config.module_mode());
        assert!(!config.verbose);
        assert!(config.debug.is_none());
        assert!(!config.async_stacks);
        assert!(!config.wpt_mode);
    }

    #[test]
    fn recursion_limit_is_at_least_2() {
        for value in ["0", "1", "-1", "deep"] {
            assert_eq!(
                parse_recursion_limit(value),
                Err(format!("{value:?} is not a depth of at least 2"))
            );
        }
        assert_eq!(parse_recursion_limit("2"), Ok(2));
        assert_eq!(parse_recursion_limit("350"), Ok(350));
    }

    #[test]
    fn debug_flag_selects_the_stdio_transport() {
        let config = RuntimeConfig::from_arg_string("--debug=stdio main.js").unwrap();
        assert_eq!(
            config.debug,
            Some(DebugConfig {
                transport: DebugTransport::Stdio
            })
        );
        let short = RuntimeConfig::from_arg_string("-d stdio main.js").unwrap();
        assert_eq!(short.debug, config.debug);
        assert_eq!(short.script_path, "main.js");
    }

    fn debug(s: &str) -> Result<DebugConfig, String> {
        s.parse::<DebugConfig>()
    }

    #[test]
    fn debug_listen_forms() {
        use std::net::{IpAddr, Ipv4Addr};
        let local = IpAddr::V4(Ipv4Addr::LOCALHOST);
        assert_eq!(
            debug("listen:9229").unwrap().transport,
            DebugTransport::Listen {
                addr: local,
                port: 9229,
                wait: false
            }
        );
        assert_eq!(
            debug("listen:0.0.0.0:9229,wait").unwrap().transport,
            DebugTransport::Listen {
                addr: "0.0.0.0".parse().unwrap(),
                port: 9229,
                wait: true
            }
        );
        for form in ["listen:::1:9229", "listen:[::1]:9229"] {
            assert_eq!(
                debug(form).unwrap().transport,
                DebugTransport::Listen {
                    addr: "::1".parse().unwrap(),
                    port: 9229,
                    wait: false
                },
                "{form}"
            );
        }
        assert!(debug("listen:9229,timeout=5")
            .unwrap_err()
            .contains("timeout"));
        assert!(debug("listen:notaport").unwrap_err().contains("notaport"));
        assert!(debug("listen:70000").unwrap_err().contains("70000"));
        assert!(debug("listen:1.2.3:9229").unwrap_err().contains("1.2.3"));
        assert!(debug("listen:[::1:9229").unwrap_err().contains("[::1"));
        assert!(debug("listen:+9229").unwrap_err().contains("+9229"));
        assert!(debug("listen:").unwrap_err().contains("port"));
    }

    #[test]
    fn debug_listen_accepts_port_zero() {
        assert!(matches!(
            debug("listen:0").unwrap().transport,
            DebugTransport::Listen { port: 0, .. }
        ));
    }

    #[test]
    fn debug_connect_forms() {
        assert_eq!(
            debug("connect:localhost:9230").unwrap().transport,
            DebugTransport::Connect {
                host: "localhost".into(),
                port: 9230,
                timeout: Some(std::time::Duration::from_millis(1000)),
            }
        );
        for form in ["connect:::1:9230", "connect:[::1]:9230"] {
            assert_eq!(
                debug(form).unwrap().transport,
                DebugTransport::Connect {
                    host: "::1".into(),
                    port: 9230,
                    timeout: Some(std::time::Duration::from_millis(1000)),
                },
                "{form}"
            );
        }
        assert!(matches!(
            debug("connect:h:1,timeout=0").unwrap().transport,
            DebugTransport::Connect { timeout: None, .. }
        ));
        assert!(debug("connect:h:1,timeout=-1").unwrap_err().contains("-1"));
        assert_eq!(
            debug("connect:10.0.0.2:9230,timeout=250")
                .unwrap()
                .transport,
            DebugTransport::Connect {
                host: "10.0.0.2".into(),
                port: 9230,
                timeout: Some(std::time::Duration::from_millis(250)),
            }
        );
        assert!(debug("connect:9230").unwrap_err().contains("host"));
        let err = debug("connect:host").unwrap_err();
        assert!(
            err.contains("<port>") && err.contains("connect:host"),
            "{err}"
        );
        assert!(debug("connect:h:1,wait").unwrap_err().contains("wait"));
        assert!(debug("connect:h:0").unwrap_err().contains("port `0`"));
        assert!(debug("connect:h:+1").unwrap_err().contains("+1"));
        let err = debug("connect:::1").unwrap_err();
        assert!(err.contains("host"), "{err}");
    }

    #[test]
    fn debug_stdio_takes_no_options() {
        assert!(debug("stdio,wait").unwrap_err().contains("wait"));
        assert!(debug("stdio,")
            .unwrap_err()
            .contains("unknown debug option ``"));
    }

    #[test]
    fn debug_flag_rejects_unknown_transports() {
        let err = RuntimeConfig::from_arg_string("--debug=tcp main.js").unwrap_err();
        assert!(
            err.to_string().contains("unknown debug transport `tcp`"),
            "{err}"
        );
    }

    #[test]
    fn serve_timeouts_default_to_no_limit_outside_wpt_mode() {
        let config = RuntimeConfig::default();
        assert_eq!(config.dispatch_timeout(), None);
        assert_eq!(config.response_body_timeout(), None);
        assert_eq!(config.waituntil_timeout(), None);

        // WPT runs want a stuck test cut off rather than stalling the run.
        let wpt = RuntimeConfig::from_arg_string("--wpt-mode").unwrap();
        assert_eq!(wpt.dispatch_timeout(), Some(WPT_SERVE_TIMEOUT));
        assert_eq!(wpt.response_body_timeout(), Some(WPT_SERVE_TIMEOUT));
        assert_eq!(wpt.waituntil_timeout(), Some(WPT_SERVE_TIMEOUT));

        // An explicit value wins over either default. `0` means no limit at all.
        let explicit = RuntimeConfig::from_arg_string(
            "--wpt-mode --dispatch-timeout 5 --response-body-timeout 0 --waituntil-timeout 0",
        )
        .unwrap();
        assert_eq!(explicit.dispatch_timeout(), Some(Duration::from_secs(5)));
        assert_eq!(explicit.response_body_timeout(), None);
        assert_eq!(explicit.waituntil_timeout(), None);
    }

    #[test]
    fn end_to_end_timeout_has_no_wpt_default() {
        // The per-phase timeouts already bound a WPT run; a wall clock over their sum is
        // opt-in everywhere.
        assert_eq!(RuntimeConfig::default().end_to_end_timeout(), None);
        let wpt = RuntimeConfig::from_arg_string("--wpt-mode").unwrap();
        assert_eq!(wpt.end_to_end_timeout(), None);
        let explicit = RuntimeConfig::from_arg_string("--end-to-end-timeout 30").unwrap();
        assert_eq!(explicit.end_to_end_timeout(), Some(Duration::from_secs(30)));
    }

    #[test]
    fn a_phase_timeout_longer_than_end_to_end_is_rejected() {
        // A phase that could never use its full window is rejected.
        for phase in ["dispatch", "response-body", "waituntil"] {
            let config = RuntimeConfig::from_arg_string(&format!(
                "--end-to-end-timeout 10 --{phase}-timeout 11"
            ))
            .unwrap();
            let error = config.validate_serve_timeouts().unwrap_err();
            assert!(
                error.contains(&format!("--{phase}-timeout")) && error.contains("10"),
                "error should name the offending flag and the limit, got: {error}"
            );
        }
        let config =
            RuntimeConfig::from_arg_string("--end-to-end-timeout 0.25 --response-body-timeout 0.3")
                .unwrap();
        let error = config.validate_serve_timeouts().unwrap_err();
        assert!(
            error.contains("--response-body-timeout 0.3") && error.contains("0.25"),
            "{error}"
        );
    }

    #[test]
    fn timeouts_within_end_to_end_validate() {
        // Equal is fine, shorter is fine, and unlimited phases under a finite end_to_end are
        // fine — that is "no own bound, capped end-to-end", not a contradiction.
        for args in [
            "--end-to-end-timeout 10 --dispatch-timeout 10",
            "--end-to-end-timeout 10 --dispatch-timeout 2 --response-body-timeout 5",
            "--end-to-end-timeout 10",
            "--end-to-end-timeout 10 --waituntil-timeout 0",
            "--dispatch-timeout 500",
        ] {
            let config = RuntimeConfig::from_arg_string(args).unwrap();
            assert_eq!(config.validate_serve_timeouts(), Ok(()), "for: {args}");
        }
    }

    #[test]
    fn wpt_defaults_do_not_trip_end_to_end_validation() {
        // WPT mode defaults the phase timeouts to 120s; an explicit shorter end_to_end must not
        // be rejected on account of defaults the user never set — the deadline simply cuts
        // earlier.
        let config = RuntimeConfig::from_arg_string("--wpt-mode --end-to-end-timeout 30").unwrap();
        assert_eq!(config.validate_serve_timeouts(), Ok(()));
    }

    #[test]
    fn a_byte_size_renders_the_largest_unit_that_divides_it_exactly() {
        assert_eq!(ByteSize::gib(2).to_string(), "2GiB");
        assert_eq!(ByteSize::mib(512).to_string(), "512MiB");
        assert_eq!(ByteSize::kib(64).to_string(), "64KiB");
        assert_eq!(ByteSize::new(0).to_string(), "0B");
        // A size not divisible by any unit stays in bytes rather than rounding: what `--help`
        // prints has to parse back to the number it printed.
        assert_eq!(ByteSize::new(1000).to_string(), "1000B");
        assert_eq!(ByteSize::new(1025).to_string(), "1025B");
    }

    #[test]
    fn a_byte_size_round_trips_through_display_and_parse() {
        // clap renders a `default_value_t` with `Display` and reads user input with `FromStr`, so
        // a default that did not survive the round trip would advertise a value it then rejects.
        for bytes in [
            0,
            1,
            1000,
            8 * 1024,
            64 * 1024,
            256 * 1024,
            512 * 1024 * 1024,
            u64::MAX,
        ] {
            let size = ByteSize::new(bytes);
            assert_eq!(size.to_string().parse(), Ok(size), "{size}");
        }
    }

    #[test]
    fn a_byte_size_reads_binary_and_decimal_units() {
        // The prefixes mean what they say, so `MB` is not a synonym for `MiB`.
        assert_eq!("512MiB".parse(), Ok(ByteSize::mib(512)));
        assert_eq!("512 MiB".parse(), Ok(ByteSize::mib(512)));
        assert_eq!("512mib".parse(), Ok(ByteSize::mib(512)));
        assert_eq!("512MB".parse(), Ok(ByteSize::new(512_000_000)));
        assert_eq!("64KiB".parse(), Ok(ByteSize::kib(64)));
        assert_eq!("64KB".parse(), Ok(ByteSize::new(64_000)));
        // A bare `K`/`M`/`G` is binary, as it is in `ls -h` and friends.
        assert_eq!("8K".parse(), Ok(ByteSize::kib(8)));
        // A bare number is bytes, which is all these flags took before they took units.
        assert_eq!("65536".parse(), Ok(ByteSize::kib(64)));
        assert_eq!("0".parse(), Ok(ByteSize::new(0)));
    }

    #[test]
    fn a_byte_size_refuses_what_it_cannot_represent_exactly() {
        for bad in [
            "",
            "MiB",
            "12MiBs",
            "-1",
            // Fractions would not round-trip through a byte count.
            "1.5MiB",
            "abc",
            // Past `u64`, in the number itself and in the multiplication.
            "99999999999999999999",
            "17179869184GiB",
        ] {
            assert!(bad.parse::<ByteSize>().is_err(), "{bad:?} should not parse");
        }
    }

    #[test]
    fn serve_limit_timeouts_take_zero_as_no_limit() {
        // The convention the phase timeouts already set: `0` asks for no bound at all.
        let unlimited =
            RuntimeConfig::from_arg_string("--request-read-timeout 0 --keepalive-timeout 0")
                .unwrap();
        assert_eq!(unlimited.serve_limits.request_read_timeout(), None);
        assert_eq!(unlimited.serve_limits.keepalive_timeout(), None);

        let explicit =
            RuntimeConfig::from_arg_string("--request-read-timeout 5 --keepalive-timeout 90")
                .unwrap();
        assert_eq!(
            explicit.serve_limits.request_read_timeout(),
            Some(Duration::from_secs(5))
        );
        assert_eq!(
            explicit.serve_limits.keepalive_timeout(),
            Some(Duration::from_secs(90))
        );
    }

    #[test]
    fn serve_timeouts_take_fractional_seconds() {
        let config = RuntimeConfig::from_arg_string(
            "--dispatch-timeout 0.15 --response-body-timeout 0.25 --waituntil-timeout 1.5 \
             --end-to-end-timeout 2 --request-read-timeout 0.5 --keepalive-timeout 0.75",
        )
        .unwrap();
        assert_eq!(config.dispatch_timeout(), Some(Duration::from_millis(150)));
        assert_eq!(
            config.response_body_timeout(),
            Some(Duration::from_millis(250))
        );
        assert_eq!(
            config.waituntil_timeout(),
            Some(Duration::from_millis(1500))
        );
        assert_eq!(config.end_to_end_timeout(), Some(Duration::from_secs(2)));
        assert_eq!(
            config.serve_limits.request_read_timeout(),
            Some(Duration::from_millis(500))
        );
        assert_eq!(
            config.serve_limits.keepalive_timeout(),
            Some(Duration::from_millis(750))
        );

        for bad in ["-1", "abc", "nan", "inf", ""] {
            assert!(
                RuntimeConfig::from_arg_string(&format!("--dispatch-timeout={bad}")).is_err(),
                "{bad:?} should not parse"
            );
        }
    }

    #[test]
    fn a_zero_size_or_count_limit_is_rejected() {
        // Unlike a timeout, a cap of zero is not "no limit" but a server that can accept
        // nothing at all, which is never what was meant.
        for flag in [
            "--max-connection-buffer-size",
            "--max-request-headers",
            "--max-request-body-bytes",
            "--max-connections",
        ] {
            let config = RuntimeConfig::from_arg_string(&format!("{flag} 0")).unwrap();
            let error = config.serve_limits.validate().unwrap_err();
            assert!(
                error.contains(flag),
                "the error should name the offending flag, got: {error}"
            );
        }
    }

    #[test]
    fn a_zero_drain_budget_is_a_setting_rather_than_a_mistake() {
        // Spending nothing on reaching the next request's framing boundary is a coherent
        // policy: a connection whose request body went unread closes instead of being reused.
        let config = RuntimeConfig::from_arg_string("--max-body-drain-bytes 0").unwrap();
        assert_eq!(config.serve_limits.validate(), Ok(()));
        assert_eq!(config.serve_limits.max_body_drain_bytes, ByteSize::new(0));
    }

    #[test]
    fn a_request_head_cap_below_the_read_buffer_minimum_is_rejected() {
        let config = RuntimeConfig::from_arg_string("--max-connection-buffer-size 512").unwrap();
        let error = config.serve_limits.validate().unwrap_err();
        assert!(
            error.contains("--max-connection-buffer-size"),
            "the error should name the offending flag, got: {error}"
        );

        let at_minimum =
            RuntimeConfig::from_arg_string("--max-connection-buffer-size 8KiB").unwrap();
        assert_eq!(at_minimum.serve_limits.validate(), Ok(()));
    }

    #[test]
    fn serve_limits_parse_from_the_command_line() {
        let config = RuntimeConfig::from_arg_string(
            "--max-connection-buffer-size 16KiB --max-request-headers 16 \
             --max-request-body-bytes 1MiB --max-body-drain-bytes 2048 --max-connections 8",
        )
        .unwrap();
        assert_eq!(
            config.serve_limits.max_connection_buffer_size,
            ByteSize::kib(16)
        );
        assert_eq!(config.serve_limits.max_request_headers, 16);
        assert_eq!(config.serve_limits.max_request_body_bytes, ByteSize::mib(1));
        assert_eq!(
            config.serve_limits.max_body_drain_bytes,
            ByteSize::new(2048)
        );
        assert_eq!(config.serve_limits.max_connections, 8);
        assert_eq!(config.serve_limits.validate(), Ok(()));
    }

    #[test]
    fn test_parse_args() {
        let config = RuntimeConfig::from_arg_string("-v --legacy-script app.js").unwrap();
        assert_eq!(config.script_path, "app.js");
        assert!(config.verbose);
        assert!(!config.module_mode());
    }

    #[test]
    fn web_security_restrictions_defaults_off_wpt_on_flag_wins() {
        assert!(!RuntimeConfig::default().web_security_restrictions());
        assert!(RuntimeConfig::from_arg_string("--wpt-mode")
            .unwrap()
            .web_security_restrictions());
        assert!(
            !RuntimeConfig::from_arg_string("--wpt-mode --web-security-restrictions=false")
                .unwrap()
                .web_security_restrictions()
        );
        assert!(
            RuntimeConfig::from_arg_string("--web-security-restrictions")
                .unwrap()
                .web_security_restrictions()
        );
    }

    /// The base path is the current directory for `-e`, and otherwise the absolute directory of
    /// the script.
    #[test]
    fn base_path_is_the_script_directory_or_the_current_directory() {
        let cwd = env::current_dir().unwrap();
        let base_path = |args| RuntimeConfig::from_arg_string(args).unwrap().base_path();
        assert_eq!(base_path("-e 42"), cwd);
        assert_eq!(base_path("app.js"), cwd);
        assert_eq!(base_path("/srv/js/app.js"), Path::new("/srv/js"));
        assert_eq!(base_path("sub/dir/app.js"), cwd.join("sub/dir"));
    }

    /// With `--node-compat`, script arguments that look like runtime options are script arguments.
    #[test]
    fn arguments_after_the_script_path_belong_to_a_node_compat_script() {
        for script_args in [
            &["-p", "8080"][..],
            &["-v"],
            &["--eval=1", "x"],
            &["-pe", "1"],
            &["--node-compat"],
            &["--", "-p"],
            &["a", "--serve", "1"],
        ] {
            for before in [
                &["starling", "--node-compat"][..],
                &["starling", "--node-compat", "--"],
                &["starling", "--init-location", "http://a/", "--node-compat"],
                &["starling", "--node-compat", "-vi", "init.js"],
            ] {
                let args = [before, &["app.js"][..], script_args].concat();
                let config = RuntimeConfig::from_args(args.iter().map(|arg| arg.to_string()))
                    .unwrap_or_else(|error| panic!("{args:?}: {error}"));
                assert_eq!(config.script_path, "app.js", "{args:?}");
                assert_eq!(config.script_args, script_args, "{args:?}");
                assert!(config.eval_script.is_none(), "{args:?}");
            }
        }

        let config = RuntimeConfig::from_arg_string("--node-compat -e 1+1 a -p 2").unwrap();
        assert_eq!(config.eval_script.as_deref(), Some("1+1"));
        assert!(!config.print_eval);
        assert_eq!(config.script_args, ["a", "-p", "2"]);
    }

    /// Without `--node-compat` before the script path, options are accepted after it.
    #[test]
    fn options_after_the_script_path_are_parsed_without_node_compat() {
        let config = RuntimeConfig::from_arg_string("app.js --legacy-script -i init.js").unwrap();
        assert_eq!(config.script_path, "app.js");
        assert!(!config.module_mode());
        assert_eq!(config.initializer_script_path.as_deref(), Some("init.js"));
        let config = RuntimeConfig::from_arg_string("app.js --node-compat").unwrap();
        assert!(config.node_compat);
    }

    /// `-pe` is split after an option whose value is a separate argument.
    #[test]
    fn print_eval_is_split_after_an_option_with_a_value() {
        for args in ["-i init.js -pe 1+1 a", "-i init.js -v -ep 1+1 a"] {
            let config = RuntimeConfig::from_arg_string(&format!("--node-compat {args}")).unwrap();
            assert_eq!(config.eval_script.as_deref(), Some("1+1"), "{args}");
            assert!(config.print_eval, "{args}");
            assert_eq!(config.script_args, ["a"], "{args}");
        }
    }

    #[test]
    fn script_index_skips_options_and_their_values() {
        for (args, expected) in [
            ("", 1),
            ("app.js -v", 1),
            ("-v app.js", 2),
            ("-e 1 app.js", 3),
            ("-e1 app.js", 2),
            ("-ve 1 app.js", 3),
            ("-vp 1 app.js", 3),
            ("-p -e 1 app.js", 4),
            ("-pe 1 app.js", 3),
            ("--eval=1 app.js", 2),
            ("--unknown app.js", 2),
            ("-v -- app.js", 2),
            ("-e", 2),
        ] {
            let args = split_args(args).unwrap();
            assert_eq!(script_index(&args), expected, "{args:?}");
        }
        assert_eq!(script_index(&[]), 0);
    }

    #[test]
    fn node_runtime_flags_are_split_out_before_the_script_path() {
        let config = RuntimeConfig::from_arg_string(
            "--node-compat --expose-gc --allow-node-runtime-flags -v --title=foo \
             --init-location http://example.com/ --expose_internals app.js",
        )
        .unwrap();
        assert_eq!(
            config.node_runtime_flags,
            ["--expose-gc", "--title=foo", "--expose_internals"]
        );
        assert_eq!(config.script_path, "app.js");
        assert!(config.verbose);
        assert_eq!(config.init_location.as_deref(), Some("http://example.com/"));
    }

    #[test]
    fn node_runtime_flags_are_split_out_around_an_eval_script() {
        let config = RuntimeConfig::from_arg_string(
            "--node-compat --allow-node-runtime-flags -e 1+1 --pending-deprecation",
        )
        .unwrap();
        assert_eq!(config.eval_script.as_deref(), Some("1+1"));
        assert_eq!(config.node_runtime_flags, ["--pending-deprecation"]);
        let config = RuntimeConfig::from_arg_string("--node-compat -e 1+1 a b").unwrap();
        assert_eq!(config.script_args, ["a", "b"]);
        let config = RuntimeConfig::from_arg_string("--node-compat -p 1+1 a").unwrap();
        assert_eq!(config.eval_script.as_deref(), Some("1+1"));
        assert!(config.print_eval);
        assert_eq!(config.script_args, ["a"]);
        assert!(RuntimeConfig::from_arg_string("-e 1 -p 2").is_err());
        for args in [
            "-p -e 1+1 a",
            "--print --eval 1+1 a",
            "--print --eval=1+1 a",
            "-pe 1+1 a",
        ] {
            let config = RuntimeConfig::from_arg_string(&format!("--node-compat {args}")).unwrap();
            assert_eq!(config.eval_script.as_deref(), Some("1+1"), "{args}");
            assert!(config.print_eval, "{args}");
            assert_eq!(config.script_args, ["a"], "{args}");
        }
    }

    #[test]
    fn node_runtime_flags_end_at_the_script_path_or_a_double_dash() {
        let config =
            RuntimeConfig::from_arg_string("--node-compat --allow-node-runtime-flags -- --x")
                .unwrap();
        assert_eq!(config.script_path, "--x");
        assert!(config.node_runtime_flags.is_empty());
        let config = RuntimeConfig::from_arg_string(
            "--node-compat --allow-node-runtime-flags app.js --no-warnings x",
        )
        .unwrap();
        assert!(config.node_runtime_flags.is_empty());
        assert_eq!(config.script_args, ["--no-warnings", "x"]);
    }

    #[test]
    fn node_runtime_flags_are_unknown_options_without_the_option() {
        let error = RuntimeConfig::from_arg_string("--node-compat --expose-gc app.js").unwrap_err();
        assert_eq!(error.kind(), clap::error::ErrorKind::UnknownArgument);
        let config = RuntimeConfig::from_arg_string("--node-compat app.js").unwrap();
        assert!(config.node_runtime_flags.is_empty());
    }

    #[test]
    fn node_runtime_flags_require_node_compat() {
        let error = RuntimeConfig::from_arg_string("--allow-node-runtime-flags --expose-gc app.js")
            .unwrap_err();
        assert_eq!(
            error.kind(),
            clap::error::ErrorKind::MissingRequiredArgument
        );
    }

    #[test]
    fn help_is_a_runtime_option_with_node_runtime_flags() {
        let error =
            RuntimeConfig::from_arg_string("--node-compat --allow-node-runtime-flags --help")
                .unwrap_err();
        assert_eq!(error.kind(), clap::error::ErrorKind::DisplayHelp);
    }
}
