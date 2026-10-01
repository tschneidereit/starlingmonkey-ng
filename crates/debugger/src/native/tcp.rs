// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The TCP transports: a listener that DAP clients connect to, and a connection to a listening
//! client.

use std::cell::Cell;
use std::fs::File;
use std::io::{self, ErrorKind, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::os::fd::AsRawFd;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::JoinHandle;
use std::time::Duration;

use super::threads::{
    notifying_channel, pipe, poll_readable, NotifyingReceiver, NotifyingSender, ThreadConnection,
};
use crate::connection::{Connection, Listener, LocalFuture, WRITE_TIMEOUT};

/// Bind a listener to `addr:port`, and return it with the address it is bound to. The listener
/// accepts the first connection without being asked (see [`ThreadListener`]).
pub fn listen(addr: IpAddr, port: u16) -> io::Result<(ThreadListener, SocketAddr)> {
    let listener = TcpListener::bind((addr, port))?;
    let bound = listener.local_addr()?;
    listener.set_nonblocking(true)?;
    let (stop_requested, request_stop) = pipe()?;
    // The accept thread accepts one stream per request, so one slot never blocks it.
    let (streams, incoming) = notifying_channel(1);
    let (requests, requested) = mpsc::channel();
    let thread = std::thread::Builder::new()
        .name("dap-accept".into())
        .spawn(move || accept_loop(listener, &stop_requested, requested, streams))?;
    let listener = ThreadListener {
        incoming,
        requests: Some(requests),
        requested: Cell::new(false),
        request_stop: Some(request_stop),
        thread: Some(thread),
    };
    // The first client may connect while the JS thread runs code that doesn't return to the
    // event loop, before anything asked for a connection.
    listener.request();
    Ok((listener, bound))
}

/// Connect to `host:port`. Each address to which `host` resolves is tried in turn, each attempt
/// bounded by `timeout` if it is `Some`.
pub(crate) fn connect(
    host: &str,
    port: u16,
    timeout: Option<Duration>,
) -> io::Result<ThreadConnection> {
    let mut last_error = None;
    for addr in (host, port).to_socket_addrs()? {
        let stream = match timeout {
            Some(timeout) => TcpStream::connect_timeout(&addr, timeout),
            None => TcpStream::connect(addr),
        };
        match stream {
            Ok(stream) => return open(stream, WRITE_TIMEOUT),
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.unwrap_or_else(|| {
        io::Error::new(
            ErrorKind::NotFound,
            format!("`{host}` resolves to no address"),
        )
    }))
}

/// A TCP listener whose connections are accepted by a thread, one for each request. Connections
/// that arrive while no request is outstanding wait in the listen backlog. Dropping the listener
/// stops the thread and closes the listening socket.
pub struct ThreadListener {
    /// Accepted streams in arrival order. Closed once accepting failed.
    incoming: NotifyingReceiver<TcpStream>,
    /// Each value requests one stream from the accept thread. `None` only while dropping.
    requests: Option<Sender<()>>,
    /// Set while a request is outstanding.
    requested: Cell<bool>,
    /// The write end of the pipe that the accept thread polls. Closing it stops the thread.
    /// `None` only while dropping.
    request_stop: Option<File>,
    /// `None` only while dropping.
    thread: Option<JoinHandle<()>>,
}

impl ThreadListener {
    /// Request a stream from the accept thread, unless a request is outstanding.
    fn request(&self) {
        if !self.requested.replace(true) {
            if let Some(requests) = &self.requests {
                let _ = requests.send(());
            }
        }
    }
}

impl Drop for ThreadListener {
    fn drop(&mut self) {
        drop(self.requests.take());
        drop(self.request_stop.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Listener for ThreadListener {
    fn accept_blocking(&self) -> Option<Box<dyn Connection>> {
        loop {
            self.request();
            let stream = self.incoming.recv_blocking()?;
            self.requested.set(false);
            if let Some(connection) = connection(stream) {
                return Some(connection);
            }
        }
    }

    fn try_accept(&self) -> Option<Box<dyn Connection>> {
        let stream = self.incoming.try_recv().ok()?;
        self.requested.set(false);
        connection(stream)
    }

    /// Requests a stream from the accept thread. Stays pending once accepting failed.
    fn ready(&self) -> LocalFuture<'_> {
        Box::pin(async move {
            self.request();
            self.incoming.ready().await;
            if !self.incoming.has_value() {
                std::future::pending::<()>().await;
            }
        })
    }
}

/// Returns a connection over `stream`, or `None` after printing why the connection could not be
/// set up.
fn connection(stream: TcpStream) -> Option<Box<dyn Connection>> {
    match open(stream, WRITE_TIMEOUT) {
        Ok(connection) => Some(Box::new(connection)),
        Err(error) => {
            eprintln!("debugger: setting up a client connection failed: {error}");
            None
        }
    }
}

/// Returns a connection over `stream` whose writes fail after blocking for `write_timeout`.
pub fn open(stream: TcpStream, write_timeout: Duration) -> io::Result<ThreadConnection> {
    stream.set_nodelay(true)?;
    stream.set_write_timeout(Some(write_timeout))?;
    ThreadConnection::new(stream.try_clone()?, Writer(stream), None)
}

/// Accept one connection from the nonblocking `listener` for each value that `requests`
/// receives, send it to `streams` as a blocking stream, and request an interrupt (see
/// [`super::threads::set_interrupt_handle`]). Returns once accepting fails, either
/// side of the channels is dropped, or `stop_requested` becomes readable or hangs up.
fn accept_loop(
    listener: TcpListener,
    stop_requested: &File,
    requests: Receiver<()>,
    streams: NotifyingSender<TcpStream>,
) {
    for () in requests {
        let stream = loop {
            let error = match listener
                .accept()
                .and_then(|(stream, _)| stream.set_nonblocking(false).map(|()| stream))
            {
                Ok(stream) => break stream,
                Err(error) => error,
            };
            match error.kind() {
                ErrorKind::WouldBlock => {
                    match poll_readable(listener.as_raw_fd(), stop_requested.as_raw_fd()) {
                        Ok([_, false]) => {}
                        Ok([_, true]) => return,
                        Err(error) => {
                            eprintln!("debugger: accepting clients failed: {error}");
                            return;
                        }
                    }
                }
                ErrorKind::ConnectionAborted | ErrorKind::Interrupted => {}
                _ => {
                    eprintln!("debugger: accepting clients failed: {error}");
                    return;
                }
            }
        };
        if !streams.send(stream) {
            return;
        }
        // The JS thread may be running code that doesn't return to the event loop, so we
        // interrupt it to attach the client.
        super::threads::request_interrupt();
    }
}

/// The writing side of a connection's stream. Dropping it shuts the stream down in both
/// directions, which ends the reader thread's read.
struct Writer(TcpStream);

impl Write for Writer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        let _ = self.0.shutdown(Shutdown::Both);
    }
}
