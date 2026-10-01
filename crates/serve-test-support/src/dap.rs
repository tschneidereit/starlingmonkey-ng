// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! A DAP client that drives a debuggee started with `--debug`, over stdio or TCP.

use std::collections::VecDeque;
use std::io::{self, BufReader, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::debuggee::{start_debuggee, start_with_stdio_piped, Spawned, TIMEOUT};

/// A DAP client. A method that waits for messages panics if what it waits for does not arrive
/// within [`TIMEOUT`] of the call.
pub struct Dap {
    /// `None` after a call to [`Dap::take_process`], and for a client of a process the test does
    /// not own.
    process: Option<Spawned>,
    /// The stream requests are written to. `None` once closed.
    writer: Option<Box<dyn Write + Send>>,
    /// The messages the reader thread received, or the error that ended its input.
    messages: Receiver<Result<Value, String>>,
    backlog: VecDeque<Value>,
    next_seq: i64,
}

/// What a session left when it ended.
pub struct Finished {
    /// The concatenated `output` of every `output` event.
    pub output: String,
    /// The `exitCode` of the `exited` event.
    pub exit_code: Option<i64>,
    pub status: ExitStatus,
}

impl Dap {
    /// Start `command --debug=stdio <args>`, with stderr inherited.
    pub fn spawn(command: Command, args: &[&str]) -> Self {
        Self::over_stdio(start_debuggee(command, args, Stdio::inherit()))
    }

    /// Start `command` with stdin and stdout piped, without adding `--debug=stdio`, for a debuggee
    /// configured by its environment.
    pub fn spawn_raw(command: Command) -> Self {
        Self::over_stdio(start_with_stdio_piped(command))
    }

    /// A client for `process`, whose stdin and stdout are piped.
    fn over_stdio(mut process: Spawned) -> Self {
        let child = process.child();
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        Self::from_streams(process, stdout, stdin)
    }

    /// Connect to the listener of `process` at `addr`. `process` is a debuggee started with
    /// `--debug=listen`, or the relay started with `--client`.
    pub fn attach_tcp(process: Spawned, addr: SocketAddr) -> Self {
        let stream = TcpStream::connect(addr).expect("connecting to the debug listener failed");
        Self::with_tcp(Some(process), stream)
    }

    /// Accept the connection of `process`, started with `--debug=connect`, on `listener`.
    pub fn accept_tcp(process: Spawned, listener: &TcpListener) -> Self {
        Self::with_tcp(Some(process), accept_within(listener, TIMEOUT))
    }

    /// Accept a connection on `listener` from a process the test does not own.
    pub fn accept(listener: &TcpListener) -> Self {
        Self::with_tcp(None, accept_within(listener, TIMEOUT))
    }

    /// Connect to a debug listener at `addr` that a process the test does not own opens, retrying
    /// until it accepts the connection. Panics if no connection is accepted within [`TIMEOUT`].
    pub fn connect_tcp(addr: SocketAddr) -> Self {
        let deadline = Instant::now() + TIMEOUT;
        let stream = loop {
            match TcpStream::connect(addr) {
                Ok(stream) => break stream,
                Err(error) => {
                    assert!(
                        Instant::now() < deadline,
                        "nothing accepted a connection on {addr}: {error}"
                    );
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        };
        Self::with_tcp(None, stream)
    }

    fn with_tcp(process: Option<Spawned>, stream: TcpStream) -> Self {
        stream.set_nodelay(true).unwrap();
        let reader = stream.try_clone().unwrap();
        Self::with_streams(process, reader, TcpWriter(stream))
    }

    /// A client for `process` that reads messages from `reader` on a thread and writes requests to
    /// `writer`.
    pub fn from_streams(
        process: Spawned,
        reader: impl Read + Send + 'static,
        writer: impl Write + Send + 'static,
    ) -> Self {
        Self::with_streams(Some(process), reader, writer)
    }

    fn with_streams(
        process: Option<Spawned>,
        reader: impl Read + Send + 'static,
        writer: impl Write + Send + 'static,
    ) -> Self {
        let mut reader = BufReader::new(reader);
        let (tx, messages) = mpsc::channel();
        std::thread::spawn(move || loop {
            let message = match dap_framing::read_message(&mut reader) {
                Ok(Some(body)) => serde_json::from_str(&body)
                    .map_err(|error| format!("the debuggee sent invalid JSON ({error}): {body}")),
                Ok(None) => return,
                Err(error) => Err(format!("reading a DAP message failed: {error}")),
            };
            let failed = message.is_err();
            if tx.send(message).is_err() || failed {
                return;
            }
        });
        Self {
            process,
            writer: Some(Box::new(writer)),
            messages,
            backlog: VecDeque::new(),
            next_seq: 1,
        }
    }

    /// Send a request and return its `seq`.
    pub fn send_request(&mut self, command: &str, arguments: Value) -> i64 {
        self.send_requests(&[(command, arguments)])[0]
    }

    /// Send several requests in one write, and return their `seq`s in order.
    pub fn send_requests(&mut self, requests: &[(&str, Value)]) -> Vec<i64> {
        let mut bytes = Vec::new();
        let mut seqs = Vec::with_capacity(requests.len());
        for (command, arguments) in requests {
            let seq = self.next_seq;
            self.next_seq += 1;
            let body = json!({
                "seq": seq,
                "type": "request",
                "command": command,
                "arguments": arguments,
            })
            .to_string();
            dap_framing::write_message(&mut bytes, &body).expect("writing to a `Vec`");
            seqs.push(seq);
        }
        self.write(&bytes);
        seqs
    }

    /// Send `body` in one DAP frame as it is, without a `seq`.
    pub fn send_raw(&mut self, body: &str) {
        let mut bytes = Vec::new();
        dap_framing::write_message(&mut bytes, body).expect("writing to a `Vec`");
        self.write(&bytes);
    }

    fn write(&mut self, bytes: &[u8]) {
        let writer = self
            .writer
            .as_mut()
            .expect("the connection is already closed");
        writer.write_all(bytes).expect("writing requests failed");
        writer.flush().expect("writing requests failed");
    }

    /// The response to request `seq`. Messages that arrive before it stay queued.
    pub fn response(&mut self, seq: i64) -> Value {
        self.take(Instant::now() + TIMEOUT, |message| {
            message["type"] == "response" && message["request_seq"] == seq
        })
    }

    /// Send a request, assert that it succeeded, and return the response body.
    pub fn request(&mut self, command: &str, arguments: Value) -> Value {
        let seq = self.send_request(command, arguments);
        let response = self.response(seq);
        assert_eq!(response["success"], true, "`{command}` failed: {response}");
        response["body"].clone()
    }

    /// Send a request, assert that it failed, and return the error message.
    pub fn failure(&mut self, command: &str, arguments: Value) -> String {
        let seq = self.send_request(command, arguments);
        let response = self.response(seq);
        assert_eq!(
            response["success"], false,
            "`{command}` succeeded: {response}"
        );
        response["message"].as_str().unwrap().to_string()
    }

    /// The body of the oldest `name` event, waiting for one if none is queued.
    pub fn event(&mut self, name: &str) -> Value {
        self.take(Instant::now() + TIMEOUT, is_event(name))["body"].clone()
    }

    /// Every message in arrival order, up to and including the first `name` event.
    pub fn events_until(&mut self, name: &str) -> Vec<Value> {
        let deadline = Instant::now() + TIMEOUT;
        let mut seen = Vec::new();
        loop {
            let message = self.next(deadline);
            let done = is_event(name)(&message);
            seen.push(message);
            if done {
                return seen;
            }
        }
    }

    /// `initialize`, then `attach` with `arguments`, then the `initialized` event.
    pub fn start(&mut self, arguments: Value) {
        let capabilities = self.request(
            "initialize",
            json!({
                "adapterID": "starling",
                "linesStartAt1": true,
                "columnsStartAt1": true,
                "pathFormat": "path",
            }),
        );
        assert_eq!(capabilities["supportsConfigurationDoneRequest"], true);
        self.request("attach", arguments);
        self.event("initialized");
    }

    /// Set line breakpoints in `path`, and return the response's `breakpoints`.
    pub fn set_breakpoints(&mut self, path: &Path, lines: &[u32]) -> Vec<Value> {
        let breakpoints: Vec<Value> = lines.iter().map(|line| json!({ "line": line })).collect();
        let body = self.request(
            "setBreakpoints",
            json!({ "source": { "path": path }, "breakpoints": breakpoints }),
        );
        body["breakpoints"]
            .as_array()
            .expect("a breakpoints array")
            .clone()
    }

    /// Evaluate `expression` in the REPL context, and return the response body.
    pub fn evaluate(&mut self, expression: &str) -> Value {
        self.request(
            "evaluate",
            json!({ "expression": expression, "context": "repl" }),
        )
    }

    /// Wait for an `output` event with `output` as its text. Earlier `output` events are dropped.
    pub fn wait_for_output(&mut self, output: &str) {
        let deadline = Instant::now() + TIMEOUT;
        while self.take(deadline, is_event("output"))["body"]["output"] != output {}
    }

    /// The `id`s of the frames the debuggee is paused in, innermost first.
    pub fn frame_ids(&mut self) -> Vec<Value> {
        let trace = self.request("stackTrace", json!({ "threadId": 1 }));
        trace["stackFrames"]
            .as_array()
            .unwrap()
            .iter()
            .map(|frame| frame["id"].clone())
            .collect()
    }

    /// The name and line of the innermost frame the debuggee is paused in.
    pub fn top_frame(&mut self) -> (String, u64) {
        let trace = self.request("stackTrace", json!({ "threadId": 1, "levels": 1 }));
        let frame = &trace["stackFrames"][0];
        (
            frame["name"].as_str().unwrap().to_string(),
            frame["line"].as_u64().unwrap(),
        )
    }

    /// The messages that arrived and were not taken yet, oldest first. Messages still in transit
    /// from the reader thread are not included.
    pub fn queued(&self) -> impl Iterator<Item = &Value> {
        self.backlog.iter()
    }

    /// Wait for `span`, then return the messages that arrived and were not taken yet, oldest first.
    /// For assertions that a message doesn't arrive within `span`. Returns early once the
    /// connection is closed.
    pub fn queued_after(&mut self, span: Duration) -> impl Iterator<Item = &Value> {
        let deadline = Instant::now() + span;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match self.messages.recv_timeout(remaining) {
                Ok(message) => {
                    let message = self.checked(message);
                    self.backlog.push_back(message);
                }
                Err(_) => break,
            }
        }
        self.backlog.iter()
    }

    /// Close stdin, or the sending side of a TCP connection, as a client that exits without
    /// sending `disconnect` does.
    pub fn close_sending(&mut self) {
        drop(self.writer.take());
    }

    /// Stop reading the process's stdout or the TCP connection. Its reading side closes once the
    /// next message arrives.
    pub fn stop_reading(&mut self) {
        self.messages = mpsc::channel().1;
    }

    /// Return the process and leave the connection open. The process is no longer killed when
    /// this client is dropped.
    pub fn take_process(&mut self) -> Spawned {
        self.process
            .take()
            .expect("the process was already handed off")
    }

    fn process(&mut self) -> &mut Spawned {
        self.process.as_mut().expect("the process was handed off")
    }

    /// Wait until the process closed the connection. Messages that arrive before stay queued.
    pub fn wait_for_close(&mut self) {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match self.messages.recv_timeout(remaining) {
                Ok(message) => self.backlog.push_back(self.checked(message)),
                Err(RecvTimeoutError::Disconnected) => return,
                Err(RecvTimeoutError::Timeout) => {
                    panic!("the connection stayed open for {TIMEOUT:?}")
                }
            }
        }
    }

    /// The process's exit status, or `None` while it runs.
    pub fn try_exit_status(&mut self) -> Option<ExitStatus> {
        self.process().try_wait()
    }

    /// Wait for the process to exit. Panics if it does not exit within [`TIMEOUT`].
    pub fn wait_for_exit(&mut self) -> ExitStatus {
        self.process().wait()
    }

    /// Collect `output` events until `terminated`, then wait for the process. Panics on a
    /// `stopped` event, since the debuggee then waits for a request this doesn't send.
    pub fn run_to_end(mut self) -> Finished {
        let deadline = Instant::now() + TIMEOUT;
        let mut output = String::new();
        let mut exit_code = None;
        loop {
            let message = self.next(deadline);
            if message["type"] != "event" {
                continue;
            }
            match message["event"].as_str() {
                Some("output") => {
                    output.push_str(message["body"]["output"].as_str().unwrap_or_default())
                }
                Some("exited") => exit_code = message["body"]["exitCode"].as_i64(),
                Some("terminated") => break,
                Some("stopped") => panic!(
                    "the debuggee stopped before the session ended: {message}; output so far: \
                     {output:?}"
                ),
                _ => {}
            }
        }
        self.close_sending();
        let status = self.wait_for_exit();
        Finished {
            output,
            exit_code,
            status,
        }
    }

    /// The oldest message for which `matches` is `true`, waiting for one until `deadline` if none
    /// is queued. Other messages stay queued.
    fn take(&mut self, deadline: Instant, matches: impl Fn(&Value) -> bool) -> Value {
        if let Some(index) = self.backlog.iter().position(&matches) {
            return self
                .backlog
                .remove(index)
                .expect("an index position returned");
        }
        loop {
            let message = self.receive(deadline);
            if matches(&message) {
                return message;
            }
            self.backlog.push_back(message);
        }
    }

    fn next(&mut self, deadline: Instant) -> Value {
        match self.backlog.pop_front() {
            Some(message) => message,
            None => self.receive(deadline),
        }
    }

    /// The next message from the reader thread. Panics if none arrives before `deadline`.
    fn receive(&mut self, deadline: Instant) -> Value {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            panic!(
                "no matching DAP message within {TIMEOUT:?}; queued: {:?}",
                self.backlog
            );
        }
        match self.messages.recv_timeout(remaining) {
            Ok(message) => self.checked(message),
            Err(error) => panic!(
                "no matching DAP message within {TIMEOUT:?} ({error}); queued: {:?}",
                self.backlog
            ),
        }
    }

    /// Returns the message, or panics with the error that ended the input.
    fn checked(&self, message: Result<Value, String>) -> Value {
        message.unwrap_or_else(|error| panic!("{error}; queued: {:?}", self.backlog))
    }
}

/// Returns a predicate that matches `name` events.
fn is_event(name: &str) -> impl Fn(&Value) -> bool + '_ {
    move |message| message["type"] == "event" && message["event"] == name
}

/// Accept a connection on `listener`. Panics if none arrives within `timeout`.
pub fn accept_within(listener: &TcpListener, timeout: Duration) -> TcpStream {
    listener.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + timeout;
    let stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                assert!(
                    Instant::now() < deadline,
                    "nothing connected within {timeout:?}"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(error) => panic!("accepting a connection failed: {error}"),
        }
    };
    stream.set_nonblocking(false).unwrap();
    stream
}

/// The `name` → `value` pairs of a `variables` response body.
pub fn values(variables: &Value) -> Vec<(String, String)> {
    variables["variables"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| {
            (
                v["name"].as_str().unwrap().to_string(),
                v["value"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

/// The sending side of a client's TCP connection. Dropping it shuts down the stream's write
/// direction, so the process reads the end of the stream.
struct TcpWriter(TcpStream);

impl Write for TcpWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl Drop for TcpWriter {
    fn drop(&mut self) {
        let _ = self.0.shutdown(Shutdown::Write);
    }
}
