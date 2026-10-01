// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! A connection over a blocking reader and writer, each served by its own thread.

use std::cell::{Cell, RefCell};
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use event_listener::Event;
use js::context::InterruptHandle;

use super::check;
use crate::connection::{Connection, LocalFuture, Received};
use crate::session::output_event;
use dap_framing::{read_message, write_message, FrameError};

use crate::sequencer::Sequencer;

/// The maximum number of incoming messages queued for the JS thread. The reader thread blocks while
/// the queue is full.
const INCOMING_CAPACITY: usize = 4;

/// The maximum number of outgoing messages queued for the writer thread. Senders block while the
/// queue is full.
const OUTGOING_CAPACITY: usize = 64;

/// Requests an interrupt of the debuggee's context when a message arrives. One process has at most
/// one debug session.
static INTERRUPT: Mutex<Option<InterruptHandle>> = Mutex::new(None);

/// Set the handle with which reader threads request an interrupt after receiving a message, or
/// stop requesting interrupts if `handle` is `None`.
pub(crate) fn set_interrupt_handle(handle: Option<InterruptHandle>) {
    *INTERRUPT
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = handle;
}

/// Request an interrupt with the handle set by [`set_interrupt_handle`], if there is one.
pub(crate) fn request_interrupt() {
    if let Some(handle) = &*INTERRUPT
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
    {
        handle.request();
    }
}

/// Create a channel whose receiver can wait for a value in a future, without blocking its thread.
/// At most `capacity` values are queued, and a send blocks while the queue is full.
pub(crate) fn notifying_channel<T>(capacity: usize) -> (NotifyingSender<T>, NotifyingReceiver<T>) {
    let (sender, receiver) = mpsc::sync_channel(capacity);
    let ready = Arc::new(Event::new());
    (
        NotifyingSender {
            sender: Some(sender),
            ready: Arc::clone(&ready),
        },
        NotifyingReceiver {
            receiver,
            ready,
            peeked: RefCell::new(None),
        },
    )
}

/// The sending side of a [`notifying_channel`]. Dropping it closes the channel.
pub(crate) struct NotifyingSender<T> {
    /// `None` only while dropping.
    sender: Option<SyncSender<T>>,
    ready: Arc<Event>,
}

impl<T> NotifyingSender<T> {
    /// Queue `value`, blocking while the queue is full. Returns `false` if the receiver was
    /// dropped.
    pub(crate) fn send(&self, value: T) -> bool {
        let sent = self
            .sender
            .as_ref()
            .is_some_and(|sender| sender.send(value).is_ok());
        self.ready.notify(usize::MAX);
        sent
    }
}

impl<T> Clone for NotifyingSender<T> {
    fn clone(&self) -> Self {
        NotifyingSender {
            sender: self.sender.clone(),
            ready: Arc::clone(&self.ready),
        }
    }
}

impl<T> Drop for NotifyingSender<T> {
    fn drop(&mut self) {
        // The channel is closed before the notification, so a woken receiver sees it closed.
        drop(self.sender.take());
        self.ready.notify(usize::MAX);
    }
}

/// The receiving side of a [`notifying_channel`].
pub(crate) struct NotifyingReceiver<T> {
    receiver: Receiver<T>,
    /// Notified after each value is queued, and once when the channel closes.
    ready: Arc<Event>,
    /// A value taken from `receiver` by [`NotifyingReceiver::ready`]. The next receive returns it.
    peeked: RefCell<Option<T>>,
}

impl<T> NotifyingReceiver<T> {
    /// The next value, blocking until one arrives. `None` once the channel is closed and empty.
    pub(crate) fn recv_blocking(&self) -> Option<T> {
        self.peeked.take().or_else(|| self.receiver.recv().ok())
    }

    /// The next value, blocking for at most `timeout` until one arrives. Fails with
    /// `Timeout` if none arrived, and with `Disconnected` once the channel is closed and empty.
    pub(crate) fn recv_timeout(&self, timeout: Duration) -> Result<T, RecvTimeoutError> {
        match self.peeked.take() {
            Some(value) => Ok(value),
            None => self.receiver.recv_timeout(timeout),
        }
    }

    /// The next value if one has arrived.
    pub(crate) fn try_recv(&self) -> Result<T, TryRecvError> {
        match self.peeked.take() {
            Some(value) => Ok(value),
            None => self.receiver.try_recv(),
        }
    }

    /// Resolves once [`NotifyingReceiver::try_recv`] would return a value or report the channel
    /// closed.
    pub(crate) async fn ready(&self) {
        loop {
            // The listener exists before the channel is checked, so a value queued after the
            // check notifies it.
            let ready = self.ready.listen();
            if self.peek() {
                return;
            }
            ready.await;
        }
    }

    /// Whether a value has arrived and not been received yet.
    pub(crate) fn has_value(&self) -> bool {
        self.peek() && self.peeked.borrow().is_some()
    }

    /// Whether a receive would return without blocking. Moves an arrived value into `peeked`.
    fn peek(&self) -> bool {
        let mut peeked = self.peeked.borrow_mut();
        if peeked.is_some() {
            return true;
        }
        match self.receiver.try_recv() {
            Ok(value) => {
                *peeked = Some(value);
                true
            }
            Err(TryRecvError::Empty) => false,
            Err(TryRecvError::Disconnected) => true,
        }
    }
}

/// A connection whose messages are read on one thread and written on another.
pub struct ThreadConnection {
    /// Incoming message bodies in arrival order. `None` is queued when the input ends or a write
    /// fails, which ends the connection.
    incoming: NotifyingReceiver<Option<String>>,
    /// Set once `incoming` delivered `None` or was closed.
    ended: Cell<bool>,
    /// Outgoing message bodies without `seq`. `None` after `close`.
    outgoing: RefCell<Option<SyncSender<String>>>,
    writer_thread: RefCell<Option<JoinHandle<()>>>,
    /// `None` without a capture, and after `close`.
    capture: RefCell<Option<StdioCapture>>,
}

impl ThreadConnection {
    /// Start the reader and writer threads. If `capture` is `Some`, what is written to fds 1 and
    /// 2 is sent as `output` events until `close`. After each message the reader thread receives,
    /// it requests an interrupt (see [`set_interrupt_handle`]). The connection ends when the input
    /// ends or fails, and when a write fails, such as one that timed out.
    pub fn new(
        reader: impl Read + Send + 'static,
        writer: impl Write + Send + 'static,
        capture: Option<StdioCapture>,
    ) -> io::Result<ThreadConnection> {
        let (outgoing, outgoing_rx) = mpsc::sync_channel::<String>(OUTGOING_CAPACITY);
        let capture = capture
            .map(|capture| capture.forward(&outgoing))
            .transpose()?;
        let (incoming_tx, incoming) = notifying_channel(INCOMING_CAPACITY);
        let write_failed = incoming_tx.clone();
        let writer_thread = std::thread::Builder::new()
            .name("dap-writer".into())
            .spawn(move || write_loop(writer, outgoing_rx, &write_failed))?;
        std::thread::Builder::new()
            .name("dap-reader".into())
            .spawn(move || read_loop(BufReader::new(reader), incoming_tx))?;

        Ok(ThreadConnection {
            incoming,
            ended: Cell::new(false),
            outgoing: RefCell::new(Some(outgoing)),
            writer_thread: RefCell::new(Some(writer_thread)),
            capture: RefCell::new(capture),
        })
    }
}

impl ThreadConnection {
    /// Returns `received` as a message, or records that the connection ended.
    fn take(&self, received: Option<Option<String>>) -> Option<String> {
        let message = received.flatten();
        if message.is_none() {
            self.ended.set(true);
        }
        message
    }
}

impl Connection for ThreadConnection {
    fn recv_blocking(&self) -> Option<String> {
        if self.ended.get() {
            return None;
        }
        self.take(self.incoming.recv_blocking())
    }

    fn recv_timeout(&self, timeout: Duration) -> Received {
        if self.ended.get() {
            return Received::Closed;
        }
        match self.incoming.recv_timeout(timeout) {
            Ok(received) => self
                .take(Some(received))
                .map_or(Received::Closed, Received::Message),
            Err(RecvTimeoutError::Timeout) => Received::Empty,
            Err(RecvTimeoutError::Disconnected) => {
                self.ended.set(true);
                Received::Closed
            }
        }
    }

    fn try_recv(&self) -> Received {
        if self.ended.get() {
            return Received::Closed;
        }
        match self.incoming.try_recv() {
            Ok(received) => self
                .take(Some(received))
                .map_or(Received::Closed, Received::Message),
            Err(TryRecvError::Empty) => Received::Empty,
            Err(TryRecvError::Disconnected) => {
                self.ended.set(true);
                Received::Closed
            }
        }
    }

    fn ready(&self) -> LocalFuture<'_> {
        Box::pin(self.incoming.ready())
    }

    /// Queue an outgoing message, blocking while the queue is full. Dropped after `close`, and once
    /// the writer thread stopped.
    fn send(&self, body: String) {
        if let Some(outgoing) = &*self.outgoing.borrow() {
            let _ = outgoing.send(body);
        }
    }

    /// End the capture if there is one, send `last`, and wait until every queued message is
    /// written.
    fn close(&self, last: Vec<String>) {
        let capture = self.capture.borrow_mut().take();
        if let Some(capture) = capture {
            capture.stop();
        }
        for body in last {
            self.send(body);
        }
        drop(self.outgoing.borrow_mut().take());
        let writer_thread = self.writer_thread.borrow_mut().take();
        if let Some(thread) = writer_thread {
            let _ = thread.join();
        }
    }
}

/// File descriptors 1 and 2 redirected into pipes. Once a [`ThreadConnection`] forwards them,
/// what is written to them becomes `output` events in the `stdout` and `stderr` categories.
/// Dropping a capture without calling `stop` points fds 1 and 2 at what they referred to before.
pub struct StdioCapture {
    /// The pipes' read ends and the category of their output, until forwarding starts.
    pipes: Vec<(File, &'static str)>,
    /// Copies of what fds 1 and 2 referred to before the redirection. `None` after `stop`.
    original: Option<[File; 2]>,
    /// The read end of the pipe that `stop` writes to, which the forwarding threads poll.
    stop_requested: Arc<File>,
    /// The write end of that pipe.
    request_stop: File,
    /// One receiver per forwarding thread, which receives once the thread forwarded what its pipe
    /// held when `stop` wrote to `request_stop`.
    drained: Vec<Receiver<()>>,
}

impl StdioCapture {
    /// Redirect fds 1 and 2 into pipes. If this fails, fds 1 and 2 are unchanged.
    pub(crate) fn start() -> io::Result<StdioCapture> {
        let original = [duplicate(1)?, duplicate(2)?];
        let (stop_requested, request_stop) = pipe()?;
        let (stdout, stdout_write) = pipe()?;
        let (stderr, stderr_write) = pipe()?;
        // The capture restores both fds when it is dropped, including after a failed `dup2`.
        let capture = StdioCapture {
            pipes: vec![(stdout, "stdout"), (stderr, "stderr")],
            original: Some(original),
            stop_requested: Arc::new(stop_requested),
            request_stop,
            drained: Vec::new(),
        };
        for (write_end, fd) in [(stdout_write, 1), (stderr_write, 2)] {
            // SAFETY: both descriptors are open. After `dup2`, `fd` is the only write end, and
            // `dup2` clears `FD_CLOEXEC` on it.
            check(unsafe { libc::dup2(write_end.as_raw_fd(), fd) })?;
        }
        Ok(capture)
    }

    /// Start one thread per pipe that sends what arrives on it to `outgoing` as output events.
    fn forward(mut self, outgoing: &SyncSender<String>) -> io::Result<StdioCapture> {
        for (pipe, category) in std::mem::take(&mut self.pipes) {
            let outgoing = outgoing.clone();
            let stop_requested = Arc::clone(&self.stop_requested);
            let (drained, drained_rx) = mpsc::channel();
            std::thread::Builder::new()
                .name(format!("dap-{category}"))
                .spawn(move || {
                    forward_pipe(&pipe, &stop_requested, |text| {
                        outgoing.send(output_event(category, text)).is_ok()
                    });
                    drop(outgoing);
                    let _ = drained.send(());
                    // What arrives later is discarded. The pipe stays open, so writes to it by
                    // processes that inherited the redirected fds keep succeeding.
                    let mut buffer = [0; 4096];
                    while let Ok(1..) = read_pipe(&pipe, &mut buffer) {}
                })?;
            self.drained.push(drained_rx);
        }
        Ok(self)
    }

    /// Point fds 1 and 2 at `/dev/null`, and wait until the threads forwarded what the pipes
    /// held then.
    fn stop(mut self) {
        self.original = None;
        // SAFETY: flushing every C stdio stream has no precondition.
        unsafe { libc::fflush(std::ptr::null_mut()) };
        let _ = io::stdout().flush();
        let _ = io::stderr().flush();
        if let Ok(null) = OpenOptions::new().write(true).open("/dev/null") {
            // SAFETY: both descriptors are open.
            unsafe {
                libc::dup2(null.as_raw_fd(), 1);
                libc::dup2(null.as_raw_fd(), 2);
            }
        }
        let _ = (&self.request_stop).write_all(&[0]);
        for drained in std::mem::take(&mut self.drained) {
            let _ = drained.recv();
        }
    }
}

impl Drop for StdioCapture {
    fn drop(&mut self) {
        if let Some(original) = &self.original {
            for (original, fd) in original.iter().zip([1, 2]) {
                // SAFETY: both descriptors are open.
                unsafe { libc::dup2(original.as_raw_fd(), fd) };
            }
        }
    }
}

/// Returns a copy of `fd` that child processes don't inherit.
pub(super) fn duplicate(fd: RawFd) -> io::Result<File> {
    // SAFETY: `F_DUPFD_CLOEXEC` returns a new descriptor this process owns, which `File` takes
    // over.
    Ok(unsafe { File::from_raw_fd(check(libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0))?) })
}

/// Wait until `first` or `second` is readable, has hung up or failed, retrying waits that a signal
/// interrupted. Returns whether each of them is.
pub(super) fn poll_readable(first: RawFd, second: RawFd) -> io::Result<[bool; 2]> {
    let mut fds = [first, second].map(|fd| libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    });
    loop {
        // SAFETY: `fds` holds two valid `pollfd`s.
        match check(unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) }) {
            Ok(_) => return Ok(fds.map(|fd| fd.revents != 0)),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

/// Pass what arrives on `pipe` to `forward` until `forward` returns `false`, the pipe ends, or
/// `stop_requested` becomes readable. In the last case, what `pipe` holds then is passed on before
/// this returns.
fn forward_pipe(pipe: &File, stop_requested: &File, mut forward: impl FnMut(&str) -> bool) {
    let mut buffer = [0; 4096];
    let mut forwarding = true;
    let mut text = Utf8Chunks::default();
    let mut forward = |read: usize, buffer: &[u8]| {
        if forwarding {
            let chunk = text.push(&buffer[..read]);
            if !chunk.is_empty() {
                forwarding = forward(&chunk);
            }
        }
    };
    loop {
        let Ok([data, stop]) = poll_readable(pipe.as_raw_fd(), stop_requested.as_raw_fd()) else {
            return;
        };
        if data {
            match read_pipe(pipe, &mut buffer) {
                Ok(read @ 1..) => forward(read, &buffer),
                _ => return,
            }
        } else if stop {
            // SAFETY: `pipe` is open.
            let flags = unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_GETFL) };
            // SAFETY: as above.
            unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) };
            while let Ok(read @ 1..) = read_pipe(pipe, &mut buffer) {
                forward(read, &buffer);
            }
            // SAFETY: as above.
            unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_SETFL, flags) };
            return;
        }
    }
}

/// Decodes UTF-8 that arrives in chunks. A character split between two chunks is decoded once
/// its last byte arrives. Invalid bytes become U+FFFD.
#[derive(Default)]
pub struct Utf8Chunks {
    /// The bytes of a character whose remaining bytes haven't arrived yet. At most three.
    partial: Vec<u8>,
}

impl Utf8Chunks {
    /// Returns the text that `bytes` completes, and keeps the bytes of an incomplete character
    /// at its end for the next call.
    pub fn push(&mut self, bytes: &[u8]) -> String {
        let mut input = std::mem::take(&mut self.partial);
        input.extend_from_slice(bytes);
        let mut text = String::with_capacity(input.len());
        let mut rest = &input[..];
        loop {
            match std::str::from_utf8(rest) {
                Ok(valid) => {
                    text.push_str(valid);
                    break;
                }
                Err(error) => {
                    let (valid, after) = rest.split_at(error.valid_up_to());
                    text.push_str(std::str::from_utf8(valid).expect("validated by `from_utf8`"));
                    match error.error_len() {
                        Some(invalid) => {
                            text.push(char::REPLACEMENT_CHARACTER);
                            rest = &after[invalid..];
                        }
                        None => {
                            self.partial = after.to_vec();
                            break;
                        }
                    }
                }
            }
        }
        text
    }
}

/// Read from `pipe`, retrying reads that a signal interrupted.
fn read_pipe(mut pipe: &File, buffer: &mut [u8]) -> io::Result<usize> {
    loop {
        match pipe.read(buffer) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            result => return result,
        }
    }
}

/// Returns a new pipe's read and write ends, both closed in child processes.
pub(super) fn pipe() -> io::Result<(File, File)> {
    let mut ends = [0; 2];
    // SAFETY: `ends` has room for the two descriptors `pipe` writes.
    check(unsafe { libc::pipe(ends.as_mut_ptr()) })?;
    // SAFETY: `pipe` just created both descriptors, and nothing else owns them.
    let ends = unsafe { (File::from_raw_fd(ends[0]), File::from_raw_fd(ends[1])) };
    for end in [&ends.0, &ends.1] {
        // SAFETY: the descriptor is open.
        check(unsafe { libc::fcntl(end.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) })?;
    }
    Ok(ends)
}

/// Write the messages `bodies` receives to `out` until a write fails or `bodies` is closed. A
/// failed write is reported on stderr and ends the connection: `None` is sent to `ended`, and an
/// interrupt is requested (see [`set_interrupt_handle`]).
fn write_loop(
    mut out: impl Write,
    bodies: Receiver<String>,
    ended: &NotifyingSender<Option<String>>,
) {
    let mut sequencer = Sequencer::default();
    for body in bodies {
        if let Err(error) = write_message(&mut out, &sequencer.stamp(&body)) {
            if error.kind() == io::ErrorKind::TimedOut || error.kind() == io::ErrorKind::WouldBlock
            {
                eprintln!(
                    "debugger: ended the connection: a write accepted no bytes for {} s",
                    crate::connection::WRITE_TIMEOUT.as_secs()
                );
            }
            ended.send(None);
            request_interrupt();
            return;
        }
    }
}

/// Pass the messages read from `reader` to `incoming` until the input ends or fails, and request
/// an interrupt after each (see [`set_interrupt_handle`]). Then send `None`, which ends the
/// connection, and request another interrupt. A malformed message is discarded, except one for
/// which [`FrameError::ends_input`] is `true`, which ends the input. Both are reported on stderr,
/// as is input that ends inside a message.
fn read_loop(mut reader: impl BufRead, incoming: NotifyingSender<Option<String>>) {
    read_messages(&mut reader, &incoming);
    incoming.send(None);
    request_interrupt();
}

/// Pass the messages read from `reader` to `incoming` until the input ends or fails, as described
/// for [`read_loop`].
fn read_messages(reader: &mut impl BufRead, incoming: &NotifyingSender<Option<String>>) {
    loop {
        let error = match read_message(reader) {
            Ok(Some(body)) => {
                if !incoming.send(Some(body)) {
                    return;
                }
                request_interrupt();
                continue;
            }
            Ok(None) => return,
            Err(error) => error,
        };
        match error
            .get_ref()
            .and_then(|error| error.downcast_ref::<FrameError>())
        {
            Some(&frame_error) if !frame_error.ends_input() => {
                eprintln!("debugger: discarded a malformed DAP message: {frame_error}");
                continue;
            }
            Some(_) => eprintln!("debugger: ended the connection: {error}"),
            None if matches!(
                error.kind(),
                io::ErrorKind::UnexpectedEof | io::ErrorKind::InvalidData
            ) =>
            {
                eprintln!("debugger: ended the connection: {error}");
            }
            None => {}
        }
        return;
    }
}
