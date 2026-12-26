// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! `net.Socket`: a `Duplex` over a `platform::net` TCP connection, over an HTTP/1.1 connection of
//! the host's HTTP client (see [`crate::http::host_client`]), or over a `platform::child` pipe to a
//! child process. [`crate::tls::socket`] extends it with TLS.
//!
//! A socket's state is a [`SocketState`], which extends the state of the stream with the
//! socket's connection, its byte counts and its idle timer. The reads take the reading half of
//! the connection out of the state until they end, and each write takes the writing half for as
//! long as it runs. `destroy` cancels the connect, reads and write in progress and drops the
//! connection.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::net::{IpAddr, SocketAddr};
use std::rc::{Rc, Weak};
use std::task::{Poll, Waker};
use std::time::Duration;

use js::conversion::{FromJSVal, ToJSVal};
use js::error::{ExnThrown, OutOfMemory, ThrowException};
use js::function::CallbackArgs;
use js::gc::handle::{Heap, OptionHeapExt};
use js::gc::scope::Scope;
use js::native::Value;
use js::object::{PropertyTemplate, TemplateKey};
use js::prelude::HandleValue;
use js::{Function, Object};
use platform::net::{Connection, ConnectionReader, ConnectionWriter, NetError, Received};

use super::blocklist::Rules;
use crate::buffer::buffer_from_vec;
use crate::diagnostics_channel::{publish, Topic};
use crate::errors::{validate_function, ErrorKind, NodeError, Thrown};
use crate::fs::UvError;
use crate::http::connection::ParserHandle;
use crate::http::host_client::{
    Exchange, HostWriter, Incoming, Origin, RequestError, RequestHead, ResponsePart,
};
use crate::stream::state::{StreamState, StreamStateImpl, WritableSide, R, W};
use crate::support::{
    chunk_bytes, now_ms, spawn_cancellable_with_ref, truthy, until_cancelled, Canceller,
    NativeMethod,
};
use crate::tls::link::{StreamPipe, StreamReader, StreamWriter, TlsReader, TlsWriter};

/// The halves of a connection or a pipe that no read or write in progress holds, the
/// cancellations of the reads and the write in progress, and the [`ReadPump`] of the reads. A
/// connection of the host's HTTP client only has a reading half while it has an [`Exchange`] to
/// read.
#[derive(Default)]
pub(crate) struct TcpLink {
    reader: Option<LinkReader>,
    writer: Option<LinkWriter>,
    cancel_read: Option<Canceller>,
    cancel_write: Option<Canceller>,
    /// The progress of the write in progress.
    progress: Option<WriteProgress>,
    pump: Option<Rc<ReadPump>>,
    /// The descriptor of a pipe.
    fd: Option<i32>,
    /// Whether the connection stopped delivering bytes, and the next read gets its outcome.
    stopped: bool,
    /// Whether the halves are those of a TLS connection.
    secure: bool,
}

/// The progress of a write.
struct WriteProgress {
    /// The number of bytes sent, which the write updates.
    sent: Rc<Cell<usize>>,
    /// The number of bytes sent when the idle timer last fired.
    seen: usize,
}

impl WriteProgress {
    /// Whether the write sent bytes since the last call.
    fn advanced(&mut self) -> bool {
        let sent = self.sent.get();
        std::mem::replace(&mut self.seen, sent) != sent
    }
}

/// The reading half of a connection or a pipe.
pub(crate) enum LinkReader {
    Tcp(ConnectionReader),
    Pipe(platform::child::PipeReader),
    /// The response to a request that the host's HTTP client sends.
    Http(Box<Exchange>),
    /// The JavaScript stream below a TLS connection.
    Stream(StreamReader),
    /// A TLS connection.
    Tls(Box<TlsReader>),
}

/// Why reading from a connection or a pipe failed.
pub(crate) enum ReadError {
    Net(NetError),
    Http(RequestError),
    Tls(platform::tls::TlsError),
}

impl From<NetError> for ReadError {
    fn from(error: NetError) -> Self {
        ReadError::Net(error)
    }
}

impl ReadError {
    pub(crate) fn throw(self, scope: &Scope<'_>) -> ExnThrown {
        match self {
            ReadError::Net(error) => UvError::net(&error, "read").throw(scope),
            ReadError::Http(error) => error.throw(scope),
            ReadError::Tls(error) => crate::tls::throw_session_error(scope, &error),
        }
    }
}

impl LinkReader {
    /// Make closing a TCP connection reset it. Has no effect on another half.
    pub(crate) fn reset_on_close(&self) {
        match self {
            LinkReader::Tcp(reader) => reader.reset_on_close(),
            LinkReader::Tls(reader) => reader.reset_on_close(),
            _ => {}
        }
    }

    /// The next bytes received, or how the connection ended, as [`ConnectionReader::receive`]
    /// returns them.
    pub(crate) async fn receive(&mut self) -> Result<Incoming, ReadError> {
        match self {
            LinkReader::Tcp(reader) => Ok(Incoming::Bytes(reader.receive().await?)),
            LinkReader::Pipe(reader) => Ok(Incoming::Bytes(match reader.read().await? {
                Some(bytes) => Received::Bytes(bytes),
                None => Received::End,
            })),
            LinkReader::Http(exchange) => exchange.receive().await.map_err(ReadError::Http),
            LinkReader::Stream(reader) => Ok(Incoming::Bytes(reader.receive().await)),
            LinkReader::Tls(reader) => reader.receive().await,
        }
    }

    /// Whether no more bytes will be received from this half, although the connection is open.
    fn is_done(&self) -> bool {
        matches!(self, LinkReader::Http(exchange) if exchange.is_done())
    }
}

/// The size of the pieces in which a write that waits for the connection is sent.
const WRITE_PIECE: usize = 64 * 1024;

/// The writing half of a connection or a pipe.
pub(crate) enum LinkWriter {
    Tcp(ConnectionWriter),
    Pipe(platform::child::PipeWriter),
    /// A connection of the host's HTTP client.
    Http(Box<HostWriter>),
    /// The JavaScript stream below a TLS connection.
    Stream(StreamWriter),
    /// A TLS connection.
    Tls(Box<TlsWriter>),
}

impl LinkWriter {
    /// Drop this half, and make closing a TCP connection reset it, without ending this side of
    /// the connection first. Another half is dropped normally.
    pub(crate) fn close_with_reset(self) {
        match self {
            LinkWriter::Tcp(writer) => writer.close_with_reset(),
            LinkWriter::Tls(writer) => writer.close_with_reset(),
            LinkWriter::Pipe(_) | LinkWriter::Http(_) | LinkWriter::Stream(_) => {}
        }
    }

    /// Whether bytes that [`LinkWriter::try_write`] took still wait for the connection, which
    /// writing nothing sends.
    fn has_pending(&self) -> bool {
        matches!(self, LinkWriter::Tls(writer) if writer.has_pending())
    }

    /// The exchange of a request written to a connection of the host's HTTP client, once.
    fn take_exchange(&self) -> Option<Exchange> {
        match self {
            LinkWriter::Http(writer) => writer.take_exchange(),
            _ => None,
        }
    }

    /// Send all of `data` in pieces of [`WRITE_PIECE`] bytes, adding the size of each piece sent to
    /// `sent`.
    pub(crate) async fn write(&mut self, data: &[u8], sent: &Cell<usize>) -> Result<(), NetError> {
        if self.has_pending() {
            if let LinkWriter::Tls(writer) = self {
                writer.write(&[]).await?;
            }
        }
        for piece in data.chunks(WRITE_PIECE) {
            match self {
                LinkWriter::Tcp(writer) => writer.write(piece.to_vec()).await?,
                LinkWriter::Pipe(writer) => writer.write(piece.to_vec()).await?,
                LinkWriter::Http(writer) => writer.write(piece).await,
                LinkWriter::Stream(writer) => writer.write(piece).await,
                LinkWriter::Tls(writer) => writer.write(piece).await?,
            }
            sent.set(sent.get() + piece.len());
        }
        Ok(())
    }

    /// Send as much of `data` as the connection takes without waiting, and return the bytes not
    /// sent.
    pub(crate) fn try_write(&mut self, mut data: Vec<u8>) -> Vec<u8> {
        match self {
            LinkWriter::Tcp(writer) => writer.try_write(data),
            LinkWriter::Pipe(writer) => writer.try_write(data),
            LinkWriter::Http(writer) => {
                let accepted = writer.accept(&data);
                data.split_off(accepted)
            }
            LinkWriter::Stream(_) => data,
            LinkWriter::Tls(writer) => writer.try_write(data),
        }
    }

    /// Send as much of the bytes of `view` as the connection takes without waiting, and return a
    /// copy of the bytes not sent, or `None` if allocating a copy fails.
    fn try_write_view(&mut self, view: js::ArrayBufferView<'_>) -> Option<Vec<u8>> {
        #[cfg(not(target_arch = "wasm32"))]
        if let LinkWriter::Tcp(writer) = self {
            return view.with_bytes(|bytes| {
                let sent = writer.try_send(bytes);
                js::typedarray::try_copy(&bytes[sent..])
            });
        }
        // The other connections take a buffer that they own.
        view.with_bytes(js::typedarray::try_copy)
            .map(|bytes| self.try_write(bytes))
    }

    /// End this side of the connection.
    pub(crate) async fn shutdown(&mut self) -> Result<(), NetError> {
        match self {
            LinkWriter::Tcp(writer) => writer.shutdown().await,
            LinkWriter::Pipe(writer) => writer.shutdown().await,
            LinkWriter::Http(writer) => {
                writer.shutdown();
                Ok(())
            }
            LinkWriter::Stream(writer) => {
                writer.shutdown();
                Ok(())
            }
            LinkWriter::Tls(writer) => writer.shutdown().await,
        }
    }
}

/// The bytes of a write: bytes of its own, or the bytes of an `ArrayBufferView`.
enum Chunk<'s> {
    Bytes(Vec<u8>),
    View(js::ArrayBufferView<'s>),
}

impl Chunk<'_> {
    fn len(&self) -> usize {
        match self {
            Chunk::Bytes(bytes) => bytes.len(),
            Chunk::View(view) => view.byte_length(),
        }
    }

    /// The chunk's bytes, copied from a view. Failing to allocate the copy reports out of memory.
    fn into_bytes(self, scope: &Scope<'_>) -> Result<Vec<u8>, ExnThrown> {
        match self {
            Chunk::Bytes(bytes) => Ok(bytes),
            Chunk::View(view) => view.copy_bytes(scope),
        }
    }
}

/// What a socket reads from and writes to.
#[derive(Default)]
pub(crate) enum Link {
    /// Nothing: the socket isn't connected, or was destroyed.
    #[default]
    None,
    /// A connect in progress, or one that waits for the `lookup` option's callback.
    Connecting(Connecting),
    /// A TCP connection, or a connection of the host's HTTP client.
    Tcp(TcpLink),
    /// A pipe to a child process.
    Pipe(TcpLink),
    /// The standard input of a `tty.ReadStream`.
    Stdin(crate::tty::StdinLink),
}

/// The cancellation of a connect, and its ID among the socket's connects and lookups.
pub(crate) struct Connecting {
    canceller: Canceller,
    id: u64,
}

/// The `onread` option of a socket, whose callback gets the bytes received in place of `data`
/// listeners.
#[js::must_root]
#[derive(core_runtime::Traceable)]
pub(crate) struct OnRead {
    /// The `Uint8Array` that takes the next bytes. It is `true`, as in Node.js, until
    /// `next_buffer` returned one.
    buffer: Heap<Value>,
    /// The function that returns the buffer of the next bytes, if the `buffer` option is one.
    next_buffer: Option<Heap<js::object::Object>>,
    callback: Heap<Value>,
    /// The bytes received that the callback didn't get yet.
    #[no_trace]
    waiting: VecDeque<u8>,
    /// Whether the callback gets bytes. `pause` and a callback that returns `false` unset it, and
    /// `resume` and `read` set it again.
    #[no_trace]
    reading: bool,
}

/// A write or shutdown that came while the socket was connecting: the bytes, or `None` for the
/// shutdown, the callback, and the `close` listener of a write.
#[js::must_root]
#[derive(core_runtime::Traceable)]
pub(crate) struct DeferredWrite {
    #[no_trace]
    bytes: Option<Vec<u8>>,
    callback: Heap<Value>,
    on_close: Option<Heap<js::object::Object>>,
}

/// The state of a `net.Socket`: the state of the stream, and the socket's own.
#[core_runtime::jsclass(hidden, extends = StreamState)]
pub(crate) struct SocketState {
    parent: StreamStateImpl,
    #[no_trace]
    pub(crate) link: Link,
    /// Whether `_read` was called while no read could start, so a read starts once one can.
    #[no_trace]
    pub(crate) read_pending: bool,
    #[no_trace]
    pub(crate) bytes_read: f64,
    /// The bytes handed to the connection, or waiting for the socket to connect.
    #[no_trace]
    bytes_dispatched: f64,
    /// The idle timeout in milliseconds, or 0 for none.
    #[no_trace]
    timeout: f64,
    /// The ID of the idle timer, while it is pending.
    #[no_trace]
    timer: Option<u64>,
    /// When the pending idle timer fires, in milliseconds of the monotonic clock.
    #[no_trace]
    timer_due: f64,
    /// When the socket was last active while it had a timeout, in milliseconds of the monotonic
    /// clock.
    #[no_trace]
    active_at: f64,
    #[no_trace]
    local: Option<SocketAddr>,
    /// The peer's address, which stays known after the connection closes once `_peername` was
    /// defined.
    #[no_trace]
    peer: Option<SocketAddr>,
    #[no_trace]
    peername_defined: bool,
    /// The write or shutdown waiting for the connect in progress.
    deferred: Option<DeferredWrite>,
    /// The callback of the write or shutdown in progress.
    write_callback: Option<Heap<Value>>,
    /// The value of `_handle`.
    handle: Option<Heap<js::object::Object>>,
    /// The server that accepted the socket.
    pub(crate) server: Option<Heap<js::object::Object>>,
    /// Whether the socket's connect, reads and writes keep the event loop alive: unset by `unref`
    /// and set again by `ref`.
    #[no_trace]
    pub(crate) referenced: js::promise::FutureRef,
    /// The connect waiting for the `lookup` option's callback.
    #[no_trace]
    lookup: Option<PendingLookup>,
    /// The ID of the latest connect or lookup.
    #[no_trace]
    last_id: u64,
    onread: Option<OnRead>,
    /// Whether the socket destroys itself once it reads anything, which [`guard_reads`] sets.
    #[no_trace]
    read_guard: bool,
    /// Whether a child process got the socket's pipe as one of its descriptors, so the socket
    /// doesn't read from it.
    #[no_trace]
    used_as_stdio: bool,
    /// Whether destroying the socket resets its connection, which `_reset` sets. A read or write
    /// in progress resets the connection when it drops its half once the socket was destroyed.
    #[no_trace]
    reset: bool,
    /// If `connect` connects through the host's HTTP client: whether requests use TLS.
    #[no_trace]
    host_client: Option<bool>,
    /// Whether `connect` uses the host's HTTP client, with TLS, if the host doesn't grant the
    /// connection.
    #[no_trace]
    host_fallback: bool,
    /// Set once the event loop that ran the socket's connect, reads or write was dropped before
    /// they ended, as when `--waituntil-timeout` ends the work of served requests. The socket can't
    /// be used anymore.
    #[no_trace]
    abandoned: Rc<Cell<bool>>,
    /// Whether the socket's TLS handshake didn't complete yet, or its peer wasn't accepted yet, so
    /// a write or shutdown waits in `deferred`.
    #[no_trace]
    securing: bool,
    /// The HTTP/2 session that gets the bytes received in place of the stream.
    consumer: Option<Heap<js::object::Object>>,
    /// The JavaScript stream that is the socket's connection.
    #[no_trace]
    pipe: Option<Rc<StreamPipe>>,
    /// The TLS socket that waits for the halves of the socket's connection, which reads or a write
    /// in progress hold.
    successor: Option<Heap<js::object::Object>>,
}

/// Sets a socket's `abandoned` flag if it is dropped before [`AbandonGuard::disarm`]. The futures
/// of a socket hold an `AbandonGuard` while they run.
struct AbandonGuard(Option<Rc<Cell<bool>>>);

impl AbandonGuard {
    fn new(state: &SocketState<'_>) -> Self {
        AbandonGuard(Some(Rc::clone(&state.data().abandoned)))
    }

    fn disarm(mut self) {
        self.0 = None;
    }
}

impl Drop for AbandonGuard {
    fn drop(&mut self) {
        if let Some(abandoned) = &self.0 {
            abandoned.set(true);
        }
    }
}

/// Whether `socket` is a socket whose event loop was dropped while it used its connection.
pub(crate) fn is_abandoned(scope: &Scope<'_>, socket: Object<'_>) -> Result<bool, ExnThrown> {
    Ok(
        socket_class::try_state_of(scope, socket)?
            .is_some_and(|state| state.data().abandoned.get()),
    )
}

/// Make `connect` of `socket` connect through the host's HTTP client, with TLS if `secure`.
pub(super) fn use_host_client(
    scope: &Scope<'_>,
    socket: Object<'_>,
    secure: bool,
) -> Result<(), ExnThrown> {
    socket_class::state_of(scope, socket)?
        .data_mut()
        .host_client = Some(secure);
    Ok(())
}

/// Make `connect` of `socket`, a TLS socket for `https:` requests, connect through the host's HTTP
/// client if the host doesn't grant the connection.
pub(crate) fn allow_host_fallback(scope: &Scope<'_>, socket: Object<'_>) -> Result<(), ExnThrown> {
    socket_class::state_of(scope, socket)?
        .data_mut()
        .host_fallback = true;
    Ok(())
}

/// A connect waiting for the addresses the `lookup` option's callback gives.
pub(crate) struct PendingLookup {
    id: u64,
    host: String,
    target: ConnectTarget,
    /// Whether the callback gets all addresses.
    all: bool,
    /// Whether the socket was connected or connecting already, so the connect fails once the
    /// address is known.
    in_use: bool,
}

/// Where a connect goes besides the host: the port, the address family of the addresses the
/// host resolves to (4, 6, or 0 for both) and the lookup's `getaddrinfo` flags, the `BlockList`
/// rules, the local address and port to connect from, and, for a connect that selects the address
/// family itself, the time after which it gives up on an address if there are more.
pub(crate) struct ConnectTarget {
    port: u16,
    family: u8,
    hints: u32,
    rules: Option<Rc<Rules>>,
    local_ip: Option<IpAddr>,
    local_port: u16,
    attempt_timeout: Option<Duration>,
}

#[core_runtime::jsmethods]
impl SocketState {}

impl<'s> SocketState<'s> {
    /// Whether both sides of the socket's stream are destroyed.
    pub(crate) fn destroyed(self, scope: &'s Scope<'_>) -> bool {
        (*self).duplex_destroyed(scope)
    }
}

impl SocketStateImpl {
    /// Whether the idle timer keeps the event loop alive. An idle connection of the host's HTTP
    /// client has no read in progress that does, so its timer does if the socket is referenced.
    fn timer_referenced(&self) -> bool {
        self.host_client.is_some() && self.referenced.is_referenced()
    }

    /// The peer's IP address, while the socket is connected.
    pub(crate) fn peer_ip(&self) -> Option<IpAddr> {
        self.peer
            .filter(|_| matches!(self.link, Link::Tcp(_)))
            .map(|addr| addr.ip())
    }

    /// A new ID for a connect or a lookup.
    fn next_id(&mut self) -> u64 {
        self.last_id += 1;
        self.last_id
    }

    /// Whether the connect with the ID `id` is in progress.
    fn is_connecting(&self, id: u64) -> bool {
        matches!(&self.link, Link::Connecting(connecting) if connecting.id == id)
    }

    /// Remove the write or shutdown waiting for the connect, and return its bytes, callback and
    /// `close` listener.
    #[allow(clippy::type_complexity)]
    fn take_deferred<'s>(
        &mut self,
        scope: &'s Scope<'_>,
    ) -> Option<(Option<Vec<u8>>, HandleValue<'s>, Option<Object<'s>>)> {
        let deferred = self.deferred.as_mut()?;
        let taken = (
            deferred.bytes.take(),
            deferred.callback.get(scope),
            deferred.on_close.take_rooted(scope),
        );
        self.deferred = None;
        Some(taken)
    }
}

/// The halves of a connection, and its local and its peer's address.
pub(crate) struct TakenLink {
    pub(crate) reader: LinkReader,
    pub(crate) writer: LinkWriter,
    pub(crate) addresses: Addresses,
}

/// A socket's local address, and its peer's.
pub(crate) type Addresses = (Option<SocketAddr>, Option<SocketAddr>);

/// Take the halves of the connection of `socket` for `successor`, a TLS socket. If reads or a write
/// in progress hold a half, the reads are cancelled, `None` is returned, and
/// [`crate::tls::socket::connection_available`] is called once the half is back. `None` is returned
/// as well if `socket` isn't connected.
pub(crate) fn take_link(
    scope: &Scope<'_>,
    socket: Object<'_>,
    successor: Object<'_>,
) -> Result<Option<TakenLink>, ExnThrown> {
    let state = socket_class::state_of(scope, socket)?;
    let own = socket.handle().get() == successor.handle().get();
    let mut data = state.data_mut();
    let addresses = (data.local, data.peer);
    if data.securing && !own {
        // `socket` is a TLS socket too, which offers its connection once it is secured.
        data.successor = Some(Heap::from(successor));
        return Ok(None);
    }
    let (Link::Tcp(tcp) | Link::Pipe(tcp)) = &mut data.link else {
        return Ok(None);
    };
    match (tcp.reader.take(), tcp.writer.take()) {
        (Some(reader), Some(writer)) => {
            data.successor = None;
            Ok(Some(TakenLink {
                reader,
                writer,
                addresses,
            }))
        }
        (reader, writer) => {
            tcp.reader = reader;
            tcp.writer = writer;
            if let Some(cancel) = tcp.cancel_read.take() {
                let _ = cancel.send(());
            }
            data.successor = Some(Heap::from(successor));
            Ok(None)
        }
    }
}

/// Tell the TLS socket that waits for the connection of the socket of `state` that a half is back.
fn offer_link(scope: &Scope<'_>, state: &SocketState<'_>) -> Result<bool, ExnThrown> {
    let successor = state.data().successor.get(scope);
    match successor {
        Some(successor) => {
            crate::tls::socket::connection_available(scope, successor)?;
            Ok(true)
        }
        None => Ok(false),
    }
}

/// Whether the connection of `socket` is one of the host's HTTP client.
pub(crate) fn uses_host_client(scope: &Scope<'_>, socket: Object<'_>) -> Result<bool, ExnThrown> {
    Ok(socket_class::state_of(scope, socket)?
        .data()
        .host_client
        .is_some())
}

/// The addresses of the connection of `socket`.
pub(crate) fn addresses(scope: &Scope<'_>, socket: Object<'_>) -> Result<Addresses, ExnThrown> {
    let state = socket_class::state_of(scope, socket)?;
    let data = state.data();
    Ok((data.local, data.peer))
}

/// Send the alert that the session of `socket`, a TLS socket, has for the peer, if the connection
/// takes it without waiting.
pub(crate) fn flush_alert(scope: &Scope<'_>, socket: Object<'_>) -> Result<(), ExnThrown> {
    let state = socket_class::state_of(scope, socket)?;
    if let Link::Tcp(TcpLink {
        writer: Some(LinkWriter::Tls(writer)),
        ..
    }) = &mut state.data_mut().link
    {
        writer.flush_now();
    }
    Ok(())
}

/// Mark the connection of `socket`, a TLS socket, as performing its handshake, which `canceller`
/// cancels.
pub(crate) fn begin_securing(
    scope: &Scope<'_>,
    socket: Object<'_>,
    addresses: Addresses,
    canceller: Canceller,
) -> Result<(), ExnThrown> {
    let state = socket_class::state_of(scope, socket)?;
    let mut data = state.data_mut();
    (data.local, data.peer) = addresses;
    data.link = Link::Tcp(TcpLink {
        cancel_read: Some(canceller),
        ..TcpLink::default()
    });
    Ok(())
}

/// Give `socket`, a TLS socket whose handshake completed, the halves of its connection. Reads start
/// and writes are sent once [`secured`] is called.
pub(crate) fn attach_secured(
    scope: &Scope<'_>,
    socket: Object<'_>,
    reader: LinkReader,
    writer: LinkWriter,
) -> Result<(), ExnThrown> {
    let state = socket_class::state_of(scope, socket)?;
    state.data_mut().link = Link::Tcp(TcpLink {
        reader: Some(reader),
        writer: Some(writer),
        secure: true,
        ..TcpLink::default()
    });
    Ok(())
}

/// Make the writes and the shutdown of `socket`, a TLS socket, wait for [`secured`].
pub(crate) fn hold_writes(scope: &Scope<'_>, socket: Object<'_>) -> Result<(), ExnThrown> {
    socket_class::state_of(scope, socket)?.data_mut().securing = true;
    Ok(())
}

/// Send what the session of `socket` still has to send, and start the socket's writes and reads. It
/// is a TLS socket whose handshake completed and whose peer was accepted.
pub(crate) fn secured(scope: &Scope<'_>, socket: Object<'_>) -> Result<(), ExnThrown> {
    let state = socket_class::state_of(scope, socket)?;
    let unsent = match &mut state.data_mut().link {
        Link::Tcp(tcp) => {
            if let Some(LinkWriter::Tls(writer)) = &mut tcp.writer {
                writer.release();
            }
            if tcp.writer.as_ref().is_some_and(LinkWriter::has_pending) {
                tcp.writer.take()
            } else {
                None
            }
        }
        _ => None,
    };
    match unsent {
        Some(writer) => finish_securing(scope, socket, &state, writer),
        None => start_secured(scope, socket),
    }
}

/// Send what `writer`, the writing half of `socket`, still has to send, before [`start_secured`].
fn finish_securing(
    scope: &Scope<'_>,
    socket: Object<'_>,
    state: &SocketState<'_>,
    mut writer: LinkWriter,
) -> Result<(), ExnThrown> {
    let referenced = state.data().referenced.clone();
    let canceller = spawn_cancellable_with_ref(
        scope,
        socket,
        |cancelled| async move {
            let sent = Cell::new(0);
            let result = until_cancelled(cancelled, writer.write(&[], &sent)).await?;
            Some((writer, result))
        },
        |scope, socket, (writer, result)| {
            let state = socket_class::state_of(scope, socket)?;
            if let Link::Tcp(tcp) = &mut state.data_mut().link {
                tcp.writer = Some(writer);
                tcp.cancel_write = None;
            }
            result.map_err(|error| UvError::net(&error, "write").throw(scope))?;
            Ok(scope.root_value(js::value::from_bool(true)))
        },
        |scope, socket, result| match result {
            Ok(sent) if sent.is_undefined() => Ok(()),
            Ok(_) => start_secured(scope, socket),
            Err(error) => {
                Function::call_by_name(scope, socket.handle(), c"destroy", &[error])?;
                Ok(())
            }
        },
        referenced,
    )?;
    if let Link::Tcp(tcp) = &mut state.data_mut().link {
        tcp.cancel_write = Some(canceller);
    }
    Ok(())
}

/// Start the writes and reads that waited for the handshake of `socket`.
fn start_secured(scope: &Scope<'_>, socket: Object<'_>) -> Result<(), ExnThrown> {
    let state = socket_class::state_of(scope, socket)?;
    state.data_mut().securing = false;
    if offer_link(scope, &state)? {
        return Ok(());
    }
    write_deferred(scope, socket, &state)?;
    let pending = std::mem::take(&mut state.data_mut().read_pending);
    if pending {
        start_read(scope, socket, &state)?;
    }
    // Unlike a `net.Socket`, a paused TLS socket reads too, until its buffer is full.
    let zero = scope.root_value(js::value::from_f64(0.0));
    Function::call_by_name(scope, socket.handle(), c"read", &[zero])?;
    Ok(())
}

/// Whether `socket` is a socket connected over TCP.
pub(crate) fn is_tcp(scope: &Scope<'_>, socket: Object<'_>) -> Result<bool, ExnThrown> {
    Ok(socket_class::try_state_of(scope, socket)?
        .is_some_and(|state| matches!(state.data().link, Link::Tcp(_))))
}

/// The family name of `addr`, `IPv4` or `IPv6`.
pub(crate) fn family(addr: &SocketAddr) -> &'static str {
    if addr.is_ipv4() {
        "IPv4"
    } else {
        "IPv6"
    }
}

/// `dns.ADDRCONFIG`, the lookup hint a connect without an address family passes.
const ADDRCONFIG: f64 = 1024.0;

/// The properties of the address objects that `address()` returns and `_peername` holds, in
/// Node's order.
pub(crate) static ADDRESS_PROPERTIES: PropertyTemplate = PropertyTemplate::new(&[
    TemplateKey::Name(c"address"),
    TemplateKey::Name(c"family"),
    TemplateKey::Name(c"port"),
]);

/// `{ address, family, port }` for `addr`.
pub(crate) fn address_object<'s>(
    scope: &'s Scope<'_>,
    addr: SocketAddr,
) -> Result<Object<'s>, ExnThrown> {
    Object::new_plain_with_template(
        scope,
        &ADDRESS_PROPERTIES,
        &[
            addr.ip().to_string().as_str().to_jsval_throwing(scope)?,
            family(&addr).to_jsval_throwing(scope)?,
            f64::from(addr.port()).to_jsval_throwing(scope)?,
        ],
    )
}

/// Make `connection` the connection of `socket`.
pub(super) fn attach(
    scope: &Scope<'_>,
    socket: Object<'_>,
    state: SocketState<'_>,
    connection: Connection,
) -> Result<(), ExnThrown> {
    let Connection {
        reader,
        writer,
        local_addr,
        peer_addr,
    } = connection;
    let handle = Object::new_plain(scope)?;
    {
        let mut data = state.data_mut();
        data.link = Link::Tcp(TcpLink {
            reader: Some(LinkReader::Tcp(reader)),
            writer: Some(LinkWriter::Tcp(writer)),
            ..TcpLink::default()
        });
        data.local = Some(local_addr);
        data.peer = Some(peer_addr);
        data.handle = Some(Heap::from(handle));
        data.reset = false;
    }
    socket.set_property(scope, c"connecting", false)
}

/// Make a new connection of the host's HTTP client to `origin` the connection of `socket`. The
/// peer's address is known if the host is an IP address.
fn attach_host_client(
    scope: &Scope<'_>,
    socket: Object<'_>,
    state: SocketState<'_>,
    origin: Origin,
) -> Result<(), ExnThrown> {
    let handle = Object::new_plain(scope)?;
    {
        let mut data = state.data_mut();
        data.local = None;
        data.peer = origin
            .host
            .parse::<IpAddr>()
            .ok()
            .map(|ip| SocketAddr::new(ip, origin.port));
        data.link = Link::Tcp(TcpLink {
            writer: Some(LinkWriter::Http(Box::new(HostWriter::new(origin)))),
            ..TcpLink::default()
        });
        data.handle = Some(Heap::from(handle));
        data.reset = false;
    }
    socket.set_property(scope, c"connecting", false)
}

/// Make `pipe` the pipe of `socket`, a socket of a child process's standard stream.
pub(crate) fn attach_pipe(
    scope: &Scope<'_>,
    socket: Object<'_>,
    pipe: platform::child::Pipe,
) -> Result<(), ExnThrown> {
    let state = socket_class::state_of(scope, socket)?;
    let fd = pipe.as_raw_fd();
    let (reader, writer) = pipe
        .split()
        .map_err(|error| UvError::new(error, "pipe").throw(scope))?;
    let handle = Object::new_plain(scope)?;
    let mut data = state.data_mut();
    data.link = Link::Pipe(TcpLink {
        reader: Some(LinkReader::Pipe(reader)),
        writer: Some(LinkWriter::Pipe(writer)),
        fd: Some(fd),
        ..TcpLink::default()
    });
    data.handle = Some(Heap::from(handle));
    Ok(())
}

/// Make `stream` the connection of `socket`. What it reads is to be pushed to [`stream_pipe`].
pub(super) fn attach_stream(
    scope: &Scope<'_>,
    socket: Object<'_>,
    stream: Object<'_>,
) -> Result<(), ExnThrown> {
    let handle = Object::new_plain(scope)?;
    let state = socket_class::state_of(scope, socket)?;
    let mut data = state.data_mut();
    let pipe = StreamPipe::new(stream, data.referenced.clone());
    let (reader, writer) = pipe.halves();
    data.link = Link::Tcp(TcpLink {
        reader: Some(reader),
        writer: Some(writer),
        ..TcpLink::default()
    });
    data.pipe = Some(pipe);
    data.handle = Some(Heap::from(handle));
    Ok(())
}

/// The pipe of a socket whose connection is a JavaScript stream.
pub(super) fn stream_pipe(
    scope: &Scope<'_>,
    socket: Object<'_>,
) -> Result<Option<Rc<StreamPipe>>, ExnThrown> {
    let state = socket_class::try_state_of(scope, socket)?;
    Ok(state.and_then(|state| state.data().pipe.clone()))
}

/// Whether `object` is a socket that is connected or connecting.
pub(crate) fn has_connection(scope: &Scope<'_>, object: Object<'_>) -> Result<bool, ExnThrown> {
    let state = socket_class::try_state_of(scope, object)?;
    Ok(state.is_some_and(|state| {
        let data = state.data();
        !matches!(data.link, Link::None) || data.securing || data.handle.is_some()
    }))
}

/// The HTTP/2 session that uses the connection of `object`, if it is a socket and has one.
pub(crate) fn consumer<'s>(
    scope: &'s Scope<'_>,
    object: Object<'_>,
) -> Result<Option<Object<'s>>, ExnThrown> {
    let state = socket_class::try_state_of(scope, object)?;
    Ok(state.and_then(|state| state.data().consumer.get(scope)))
}

/// Give the bytes that `socket` receives from now on to `session`, an HTTP/2 session, in place of
/// the stream. The end of the connection and its errors go to the stream.
pub(crate) fn set_consumer(
    scope: &Scope<'_>,
    socket: Object<'_>,
    session: Object<'_>,
) -> Result<(), ExnThrown> {
    let state = socket_class::state_of(scope, socket)?;
    state.data_mut().consumer = Some(Heap::from(session));
    Ok(())
}

/// Write what the HTTP/2 session of the socket of `state` holds, before the connection closes. Bytes
/// that the connection doesn't take without waiting are dropped, like those of other writes.
fn write_held(scope: &Scope<'_>, state: &SocketState<'_>) -> Result<(), ExnThrown> {
    let session = state.data().consumer.get(scope);
    let Some(session) = session else {
        return Ok(());
    };
    let held = crate::http2::take_held(scope, session)?;
    if let Link::Tcp(TcpLink {
        writer: Some(writer),
        ..
    }) = &mut state.data_mut().link
    {
        if !held.is_empty() {
            writer.try_write(held);
        }
    }
    Ok(())
}

/// Read the next bytes of the connection of `socket`, which its consumer stopped reading.
pub(crate) fn read_on(scope: &Scope<'_>, socket: Object<'_>) -> Result<(), ExnThrown> {
    if let Some(pipe) = stream_pipe(scope, socket)? {
        // The bytes that the stream reads don't go through the connection's reading half.
        let stream = pipe.stream(scope);
        Function::call_by_name(scope, stream.handle(), c"resume", js::function::EmptyArgs)?;
        return Ok(());
    }
    match socket_class::try_state_of(scope, socket)? {
        Some(state) if matches!(state.data().link, Link::Tcp(_) | Link::Pipe(_)) => {
            start_read(scope, socket, &state)
        }
        _ => Ok(()),
    }
}

/// The descriptor of the pipe of `socket`, if it is a socket over a pipe to a child process.
pub(crate) fn pipe_fd(scope: &Scope<'_>, socket: Object<'_>) -> Result<Option<i32>, ExnThrown> {
    let Some(state) = socket_class::try_state_of(scope, socket)? else {
        return Ok(None);
    };
    let fd = match &state.data().link {
        Link::Pipe(pipe) => pipe.fd,
        _ => None,
    };
    Ok(fd)
}

/// Stop reading from the pipe of `socket`, which a child process got as one of its descriptors,
/// and pause the socket, as Node.js does for a stream it passes to a child.
pub(crate) fn use_as_stdio(scope: &Scope<'_>, socket: Object<'_>) -> Result<(), ExnThrown> {
    let Some(state) = socket_class::try_state_of(scope, socket)? else {
        return Ok(());
    };
    let cancel = {
        let mut data = state.data_mut();
        data.used_as_stdio = true;
        match &mut data.link {
            Link::Pipe(pipe) => pipe.cancel_read.take(),
            _ => None,
        }
    };
    if let Some(cancel) = cancel {
        let _ = cancel.send(());
    }
    if let Some(side) = crate::stream::state::ReadableSide::try_of(scope, socket)? {
        side.get_mut()
            .flags
            .remove(crate::stream::state::R::READING);
    }
    Function::call_by_name(scope, socket.handle(), c"pause", js::function::EmptyArgs)?;
    socket.set_property(scope, c"readableFlowing", false)
}

/// Whether a child process got the pipe of `socket` as one of its descriptors.
pub(crate) fn used_as_stdio(scope: &Scope<'_>, socket: Object<'_>) -> Result<bool, ExnThrown> {
    Ok(socket_class::try_state_of(scope, socket)?.is_some_and(|state| state.data().used_as_stdio))
}

/// Drop the connection of `socket`, cancel its connect, read and write in progress, and set its
/// `connecting` to `false`, without emitting anything. The connection is reset if `_reset` asked
/// for it.
pub(super) fn release(
    scope: &Scope<'_>,
    socket: Object<'_>,
    state: SocketState<'_>,
) -> Result<(), ExnThrown> {
    let (link, reset) = {
        let mut data = state.data_mut();
        data.handle = None;
        data.lookup = None;
        (std::mem::take(&mut data.link), data.reset)
    };
    match link {
        Link::Connecting(connecting) => {
            let _ = connecting.canceller.send(());
        }
        Link::Tcp(mut tcp) | Link::Pipe(mut tcp) => {
            if reset {
                tcp.reader.iter().for_each(LinkReader::reset_on_close);
                if let Some(writer) = tcp.writer.take() {
                    writer.close_with_reset();
                }
            }
            for canceller in [tcp.cancel_read, tcp.cancel_write].into_iter().flatten() {
                let _ = canceller.send(());
            }
        }
        Link::Stdin(_) | Link::None => {}
    }
    socket.set_property(scope, c"connecting", false)
}

/// Set whether the socket of `state` keeps the event loop running.
fn set_referenced(state: &SocketState<'_>, referenced: bool) {
    let data = state.data();
    data.referenced.set_referenced(referenced);
    if let Some(id) = data.timer {
        core_runtime::event_loop::with_active_event_loop(|event_loop| {
            event_loop.set_js_timer_ref(id, data.timer_referenced())
        });
    }
}

/// Record activity on the socket of `state`, which restarts its idle timer, if the socket has a
/// timeout. The timer starts if it isn't pending.
fn touch(scope: &Scope<'_>, socket: Object<'_>, state: &SocketState<'_>) -> Result<(), ExnThrown> {
    let (timeout, pending) = {
        let mut data = state.data_mut();
        if data.timeout <= 0.0 {
            return Ok(());
        }
        data.active_at = now_ms();
        (data.timeout, data.timer.is_some_and(on_active_loop))
    };
    if !pending {
        clear_timer(state);
        arm_timer(scope, socket, state, timeout)?;
    }
    Ok(())
}

/// Whether the timer `id` is pending on the active event loop. An agent can give a socket to a
/// served request after the request that started the socket's timer finished.
fn on_active_loop(id: u64) -> bool {
    core_runtime::event_loop::with_active_event_loop(|event_loop| event_loop.has_js_timer(id))
        .unwrap_or(false)
}

/// Start the idle timer of `socket`, which fires after `delay` milliseconds and keeps the event
/// loop alive if [`SocketStateImpl::timer_referenced`] returns `true`.
fn arm_timer(
    scope: &Scope<'_>,
    socket: Object<'_>,
    state: &SocketState<'_>,
    delay: f64,
) -> Result<(), ExnThrown> {
    let callback = crate::support::shared_function(scope, on_idle_timer, 0)?;
    let callable =
        js::Callable::from_jsval_throwing(scope, callback.to_jsval_throwing(scope)?, ())?;
    let id = core_runtime::event_loop::timer::start_timer(
        scope,
        callable,
        socket.to_jsval_throwing(scope)?,
        &[],
        Duration::from_millis(delay.ceil() as u64),
        false,
        None,
    )
    .ok_or_else(|| core_runtime::event_loop::throw_no_event_loop(scope, "socket.setTimeout"))?;
    let referenced = state.data().timer_referenced();
    core_runtime::event_loop::with_active_event_loop(|event_loop| {
        event_loop.set_js_timer_ref(id, referenced)
    });
    let mut data = state.data_mut();
    data.timer = Some(id);
    data.timer_due = now_ms() + delay.ceil();
    Ok(())
}

/// Cancel the idle timer of the socket of `state`, if it is pending.
fn clear_timer(state: &SocketState<'_>) {
    if let Some(id) = state.data_mut().timer.take() {
        core_runtime::event_loop::with_active_event_loop(|event_loop| {
            event_loop.clear_js_timer(id)
        });
    }
}

/// The idle timer callback, whose `this` is the socket: emit `timeout` if the socket was idle for
/// its timeout, and otherwise wait for the rest of it. A write in progress that sent bytes since
/// the timer last fired restarts the timer, as in Node.js.
fn on_idle_timer(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let socket = crate::support::this_object(scope, &args)?;
    let Some(state) = socket_class::try_state_of(scope, socket)? else {
        return Ok(js::value::undefined());
    };
    let (timeout, active_at) = {
        let mut data = state.data_mut();
        data.timer = None;
        (data.timeout, data.active_at)
    };
    if timeout <= 0.0 {
        return Ok(js::value::undefined());
    }
    let remaining = active_at + timeout - now_ms();
    if remaining >= 1.0 {
        arm_timer(scope, socket, &state, remaining)?;
        return Ok(js::value::undefined());
    }
    let writing = match &mut state.data_mut().link {
        Link::Tcp(tcp) | Link::Pipe(tcp) => {
            tcp.progress.as_mut().is_some_and(WriteProgress::advanced)
        }
        _ => false,
    };
    if writing {
        touch(scope, socket, &state)?;
        return Ok(js::value::undefined());
    }
    crate::events::emit(scope, socket, c"timeout", &[])?;
    Ok(js::value::undefined())
}

enum ConnectFailure {
    /// A network error, and the address it occurred for, if any.
    Net(NetError, Option<SocketAddr>),
    /// The socket's `BlockList` blocks the address.
    Blocked(IpAddr),
}

impl ConnectFailure {
    fn is_access_denied(&self) -> bool {
        matches!(self, ConnectFailure::Net(error, _) if error.is_access_denied())
    }
}

/// What a socket is connected with.
enum Established {
    Tcp(Connection),
    /// The host's HTTP client, which connects to the origin when it sends a request.
    HostClient(Origin),
}

/// The outcome of a connect: the connection, or why each address failed, in order. The failures
/// aren't empty.
struct Connected {
    result: Result<Established, Vec<ConnectFailure>>,
    /// The addresses connected to, if the connect selected the address family itself among
    /// several addresses.
    attempted: Option<Vec<SocketAddr>>,
}

/// The body of the connect: resolve `host` to the addresses of the target's address family and
/// lookup flags, unless `addrs` gives its addresses, and connect to the first address that the
/// target's rules don't block and that accepts, within the target's attempt timeout unless it is
/// the last address. The connect is from the target's local address and port if it has either,
/// with the unspecified address of the address's family in place of a missing local address.
async fn connect_to(host: String, addrs: Option<Vec<IpAddr>>, target: ConnectTarget) -> Connected {
    let ConnectTarget {
        port,
        family,
        hints,
        rules,
        local_ip,
        local_port,
        attempt_timeout,
    } = target;
    let addrs = match addrs {
        Some(addrs) => addrs,
        None => match platform::net::resolve(&host).await {
            Ok(addrs) => crate::dns::addresses_of_family(addrs, family, hints),
            Err(error) => {
                return Connected {
                    result: Err(vec![ConnectFailure::Net(error, None)]),
                    attempted: None,
                }
            }
        },
    };
    let several = attempt_timeout.is_some() && addrs.len() > 1;
    let mut attempted = Vec::new();
    let mut failures = Vec::new();
    let mut connected = None;
    let count = addrs.len();
    for (index, addr) in addrs.into_iter().enumerate() {
        if rules.as_ref().is_some_and(|rules| rules.blocks(addr)) {
            failures.push(ConnectFailure::Blocked(addr));
            continue;
        }
        let local = (local_ip.is_some() || local_port != 0).then(|| {
            let ip = local_ip.unwrap_or(match addr {
                IpAddr::V4(_) => IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED),
                IpAddr::V6(_) => IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED),
            });
            SocketAddr::new(ip, local_port)
        });
        let addr = SocketAddr::new(addr, port);
        attempted.push(addr);
        let timeout = attempt_timeout.filter(|_| index + 1 < count);
        match platform::net::connect_stream_from(addr, local, timeout).await {
            Ok(connection) => {
                connected = Some(connection);
                break;
            }
            Err(error) => failures.push(ConnectFailure::Net(error, Some(addr))),
        }
    }
    if connected.is_none() && failures.is_empty() {
        failures.push(ConnectFailure::Net(NetError::NoAddress(host), None));
    }
    Connected {
        result: connected.map(Established::Tcp).ok_or(failures),
        attempted: several.then_some(attempted),
    }
}

/// The outcome of a connect to `host` through the host's HTTP client, with TLS if `secure`. It
/// fails if the target's rules block `host` or one of `addrs`, the addresses the `lookup` option
/// gave. The client looks `host` up itself.
fn connect_host_client(
    host: String,
    addrs: Option<Vec<IpAddr>>,
    target: &ConnectTarget,
    secure: bool,
) -> Connected {
    let addrs = addrs.unwrap_or_else(|| host.parse().into_iter().collect());
    let blocked = addrs.into_iter().find(|addr| {
        target
            .rules
            .as_ref()
            .is_some_and(|rules| rules.blocks(*addr))
    });
    let origin = Origin {
        secure,
        host,
        port: target.port,
    };
    Connected {
        result: match blocked {
            Some(addr) => Err(vec![ConnectFailure::Blocked(addr)]),
            None => Ok(Established::HostClient(origin)),
        },
        attempted: None,
    }
}

/// The error of a connect to `host` that failed with `failure`.
fn connect_error<'s>(
    scope: &'s Scope<'_>,
    host: &str,
    failure: ConnectFailure,
) -> Result<HandleValue<'s>, ExnThrown> {
    match failure {
        ConnectFailure::Blocked(ip) => NodeError::new(
            ErrorKind::Error,
            "ERR_IP_BLOCKED",
            format!("IP({ip}) is blocked by net.BlockList"),
        )
        .to_value(scope),
        ConnectFailure::Net(error, Some(addr)) => UvError::net(&error, "connect")
            .host_port(Some(&addr.ip().to_string()), addr.port())
            .into_value(scope),
        ConnectFailure::Net(error, None) => UvError::net(&error, "getaddrinfo")
            .suffix(format!(" {host}"))
            .hostname(host)
            .into_value(scope),
    }
}

/// Node.js's `NodeAggregateError` of `errors`: an `AggregateError` with the `code` of the first
/// error.
fn connect_errors<'s>(
    scope: &'s Scope<'_>,
    errors: &[HandleValue<'s>],
) -> Result<HandleValue<'s>, ExnThrown> {
    let code = match errors.first() {
        Some(first) => {
            Object::from_jsval_throwing(scope, *first, ())?.get_property(scope, c"code")?
        }
        None => HandleValue::undefined(),
    };
    let list = js::Array::with_contents(scope, errors)?;
    let key = js::class_spec::JSProtoKey::JSProto_AggregateError;
    let class = crate::support::class_object(scope, key)?;
    let error = Function::construct(scope, class, &[(*list).to_jsval_throwing(scope)?])?;
    error.set_property(scope, c"code", code)?;
    error.to_jsval_throwing(scope)
}

/// Make `socket` destroy itself once it reads data or the end of the connection while `guard`,
/// without emitting them, and start reading now. The socket is destroyed at once if its
/// connection already stopped delivering bytes. Sockets of other classes are left alone.
pub(crate) fn guard_reads(
    scope: &Scope<'_>,
    socket: Object<'_>,
    guard: bool,
) -> Result<(), ExnThrown> {
    let Some(state) = socket_class::try_state_of(scope, socket)? else {
        return Ok(());
    };
    state.data_mut().read_guard = guard;
    if !guard {
        return Ok(());
    }
    let stopped = match &state.data().link {
        Link::Tcp(tcp) => tcp.stopped,
        _ => return Ok(()),
    };
    if stopped {
        Function::call_by_name(scope, socket.handle(), c"destroy", js::function::EmptyArgs)?;
        return Ok(());
    }
    start_read(scope, socket, &state)
}

/// Start the first read of `socket` unless it is paused, so `end` is emitted even without a
/// consumer.
pub(crate) fn read_zero(scope: &Scope<'_>, socket: Object<'_>) -> Result<(), ExnThrown> {
    let paused =
        Function::call_by_name(scope, socket.handle(), c"isPaused", js::function::EmptyArgs)?;
    if !js::conversion::to_boolean(paused) {
        let zero = scope.root_value(js::value::from_f64(0.0));
        Function::call_by_name(scope, socket.handle(), c"read", &[zero])?;
    }
    Ok(())
}

/// The completion of a connect: emit `connect`, `secureConnect` for a connection with TLS, and
/// `ready`, and start reading, or destroy the socket with the error. Does nothing for `undefined`,
/// the result of a connect that isn't the socket's current one.
fn connect_done(
    scope: &Scope<'_>,
    socket: Object<'_>,
    result: Result<HandleValue<'_>, HandleValue<'_>>,
) -> Result<(), ExnThrown> {
    match result {
        Ok(attached) if attached.is_undefined() => return Ok(()),
        Ok(_) => {}
        Err(error) => {
            Function::call_by_name(scope, socket.handle(), c"destroy", &[error])?;
            return Ok(());
        }
    }
    let Some(state) = socket_class::try_state_of(scope, socket)? else {
        return Ok(());
    };
    if state.destroyed(scope) || !matches!(state.data().link, Link::Tcp(_)) {
        return Ok(());
    }
    touch(scope, socket, &state)?;
    crate::events::emit(scope, socket, c"connect", &[])?;
    let secure = state.data().host_client == Some(true);
    if secure {
        crate::events::emit(scope, socket, c"secureConnect", &[])?;
    }
    if !state.data().securing {
        write_deferred(scope, socket, &state)?;
    }
    crate::events::emit(scope, socket, c"ready", &[])?;
    let pending = std::mem::take(&mut state.data_mut().read_pending);
    if pending {
        start_read(scope, socket, &state)?;
    }
    read_zero(scope, socket)
}

/// Start the write or shutdown that waited for `socket` to connect, if there is one.
fn write_deferred(
    scope: &Scope<'_>,
    socket: Object<'_>,
    state: &SocketState<'_>,
) -> Result<(), ExnThrown> {
    let deferred = state.data_mut().take_deferred(scope);
    if let Some((bytes, callback, on_close)) = deferred {
        if let Some(on_close) = on_close {
            crate::events::listen(scope, socket, c"removeListener", c"close", on_close)?;
        }
        write_or_shutdown(scope, socket, state, bytes.map(Chunk::Bytes), callback)?;
    }
    Ok(())
}

/// Connect `socket` to `target` on `host`, or on `addrs` if they are given, with [`connect_to`], or
/// with [`connect_host_client`] if the socket uses the host's HTTP client.
fn connect(
    scope: &Scope<'_>,
    socket: Object<'_>,
    state: &SocketState<'_>,
    host: String,
    addrs: Option<Vec<IpAddr>>,
    target: ConnectTarget,
) -> Result<(), ExnThrown> {
    socket.set_property(scope, c"connecting", true)?;
    let name = host.clone();
    let (id, referenced, host_client) = {
        let mut data = state.data_mut();
        (data.next_id(), data.referenced.clone(), data.host_client)
    };
    let guard = AbandonGuard::new(state);
    let port = target.port;
    let canceller = spawn_cancellable_with_ref(
        scope,
        socket,
        |cancelled| async move {
            let connected = until_cancelled(cancelled, async {
                match host_client {
                    Some(secure) => connect_host_client(name, addrs, &target, secure),
                    None => connect_to(name, addrs, target).await,
                }
            })
            .await;
            guard.disarm();
            connected
        },
        move |scope, socket, Connected { result, attempted }| {
            let Some(state) = socket_class::try_state_of(scope, socket)? else {
                return Ok(HandleValue::undefined());
            };
            if !state.data().is_connecting(id) {
                // The socket was destroyed, and possibly connects again, so this connection is
                // dropped.
                return Ok(HandleValue::undefined());
            }
            let denied = matches!(&result, Err(failures)
                if failures.iter().all(ConnectFailure::is_access_denied));
            let (result, attempted) = if denied && state.data().host_fallback {
                state.data_mut().host_client = Some(true);
                let origin = Origin {
                    secure: true,
                    host: host.clone(),
                    port,
                };
                (Ok(Established::HostClient(origin)), None)
            } else {
                (result, attempted)
            };
            if let Some(attempted) = attempted {
                let addresses: Vec<String> = attempted
                    .iter()
                    .map(|addr| format!("{}:{}", addr.ip(), addr.port()))
                    .collect();
                let addresses: Vec<&str> = addresses.iter().map(String::as_str).collect();
                let addresses = js::Array::with_contents(scope, &addresses)?;
                socket.set_property(scope, c"autoSelectFamilyAttemptedAddresses", *addresses)?;
                if let Err(failures) = result {
                    let errors = failures
                        .into_iter()
                        .map(|failure| connect_error(scope, &host, failure))
                        .collect::<Result<Vec<_>, _>>()?;
                    let error = connect_errors(scope, &errors)?;
                    return Err(js::exception::throw_value(scope, error));
                }
            }
            match result {
                Ok(established) => {
                    match established {
                        Established::Tcp(connection) => attach(scope, socket, state, connection)?,
                        Established::HostClient(origin) => {
                            attach_host_client(scope, socket, state, origin)?
                        }
                    }
                    Ok(scope.root_value(js::value::from_bool(true)))
                }
                Err(failures) => {
                    let failure = failures.into_iter().next_back().ok_or(ExnThrown)?;
                    let error = connect_error(scope, &host, failure)?;
                    Err(js::exception::throw_value(scope, error))
                }
            }
        },
        connect_done,
        referenced,
    )?;
    state.data_mut().link = Link::Connecting(Connecting { canceller, id });
    Ok(())
}

/// Call the `lookup` option `lookup` of the connect of `socket` with the host of `pending` and the
/// `family` and `hints` of `options`, and wait for its callback, as Node.js's `lookupAndConnect`
/// does. A socket that was in use keeps its connection or connect until then.
fn connect_after_lookup(
    scope: &Scope<'_>,
    socket: Object<'_>,
    state: &SocketState<'_>,
    lookup: HandleValue<'_>,
    options: Object<'_>,
    pending: PendingLookup,
) -> Result<(), ExnThrown> {
    socket.set_property(scope, c"connecting", true)?;
    let family = options.get_property(scope, c"family")?;
    let hints = options.get_property(scope, c"hints")?;
    let host = pending.host.clone();
    let all = pending.all;
    let id = pending.id;
    {
        let mut data = state.data_mut();
        if !pending.in_use {
            let (canceller, _) = futures_channel::oneshot::channel();
            data.link = Link::Connecting(Connecting { canceller, id });
        }
        data.lookup = Some(pending);
    }
    let options = Object::new_plain(scope)?;
    let family = if crate::support::is_str(scope, family, c"IPv4")? {
        scope.root_value(js::value::from_f64(4.0))
    } else if crate::support::is_str(scope, family, c"IPv6")? {
        scope.root_value(js::value::from_f64(6.0))
    } else {
        family
    };
    options.set_property(scope, c"family", family)?;
    let hints = if js::conversion::to_boolean(hints) {
        hints
    } else {
        scope.root_value(js::value::from_f64(0.0))
    };
    let any_family = !(family.is_number() && matches!(family.to_number(), 4.0 | 6.0));
    if any_family && hints.is_number() && hints.to_number() == 0.0 && !cfg!(windows) {
        options.set_property(scope, c"hints", ADDRCONFIG)?;
    } else {
        options.set_property(scope, c"hints", hints)?;
    }
    if all {
        options.set_property(scope, c"all", true)?;
    }
    let payload = [
        socket.to_jsval_throwing(scope)?,
        (id as f64).to_jsval_throwing(scope)?,
    ];
    let payload = js::Array::with_contents(scope, &payload)?;
    let done = Function::new_callback(scope, c"emitLookup", 3, lookup_done, *payload)?;
    let args = [
        host.as_str().to_jsval_throwing(scope)?,
        options.to_jsval_throwing(scope)?,
        (*done).to_jsval_throwing(scope)?,
    ];
    Function::call(scope, HandleValue::undefined(), lookup, &args)?;
    Ok(())
}

/// The `connect` listener of a socket that `resetAndDestroy` was called on while it connected,
/// whose `this` is the socket: call its `_reset`.
fn reset_on_connect(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let socket = crate::support::this_object(scope, &args)?;
    Function::call_by_name(scope, socket.handle(), c"_reset", js::function::EmptyArgs)?;
    Ok(js::value::undefined())
}

/// The tick callback whose payload is a socket and whose argument is an error: destroy the
/// socket with the error, as Node.js's `connectErrorNT` does.
fn connect_error_tick(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let socket = js::function::cast_payload::<js::Object>(scope, payload);
    Function::call_by_name(scope, socket.handle(), c"destroy", &[args.get(0)])?;
    Ok(js::value::undefined())
}

/// Fail the connect of `socket` to the IP address `host` and `port` with the error `code`:
/// `EISCONN` for a socket connected over TCP from `local`, or `EALREADY` for a socket that is
/// connecting. Mark the socket connecting, and destroy it with the error in the tick queue, as
/// Node.js's `internalConnect` does when the connect of the socket's handle fails.
fn connect_in_use<'s>(
    scope: &Scope<'_>,
    socket: Object<'s>,
    code: &'static str,
    host: &str,
    port: u16,
    local: Option<SocketAddr>,
) -> Result<Object<'s>, ExnThrown> {
    socket.set_property(scope, c"connecting", true)?;
    let mut suffix = if port > 0 {
        format!(" {host}:{port}")
    } else {
        format!(" {host}")
    };
    if let Some(local) = local {
        suffix.push_str(&format!(" - Local ({}:{})", local.ip(), local.port()));
    }
    let error = UvError::net_code(code, "connect")
        .host_port(Some(host), port)
        .suffix(suffix)
        .into_value(scope)?;
    js::jobs::queue_native_tick(scope, connect_in_use_tick, socket, &[error])?;
    Ok(socket)
}

/// Fail the connect of `socket` to the address `ip` that a lookup gave, as [`connect_in_use`] does,
/// if the socket is still connected or connecting.
fn looked_up_in_use(
    scope: &Scope<'_>,
    socket: Object<'_>,
    state: &SocketState<'_>,
    ip: IpAddr,
    port: u16,
) -> Result<(), ExnThrown> {
    let (code, local) = {
        let data = state.data();
        match data.link {
            Link::Tcp(_) => ("EISCONN", data.local),
            Link::Connecting(_) => ("EALREADY", None),
            _ => return Ok(()),
        }
    };
    connect_in_use(scope, socket, code, &ip.to_string(), port, local)?;
    Ok(())
}

/// Resolve `host` for a connect of `socket`, which is connected or connecting, to `target`, and
/// then fail the connect as [`connect_in_use`] does, as Node.js's `lookupAndConnect` does for
/// such a socket. A failed lookup destroys the socket with the error in the tick queue. Nothing
/// happens if the socket stopped connecting before the lookup completed.
fn lookup_in_use(
    scope: &Scope<'_>,
    socket: Object<'_>,
    state: &SocketState<'_>,
    host: String,
    target: ConnectTarget,
) -> Result<(), ExnThrown> {
    socket.set_property(scope, c"connecting", true)?;
    let ConnectTarget {
        port,
        family,
        hints,
        ..
    } = target;
    let name = host.clone();
    let referenced = state.data().referenced.clone();
    // The lookup ignores its cancellation, so dropping the canceller doesn't cancel it.
    spawn_cancellable_with_ref(
        scope,
        socket,
        |_| async move {
            let addrs = platform::net::resolve(&name).await;
            Some(addrs.map(|addrs| crate::dns::addresses_of_family(addrs, family, hints)))
        },
        move |scope, socket, addrs| {
            if !truthy(scope, socket, c"connecting")? {
                return Ok(HandleValue::undefined());
            }
            let first = addrs.and_then(|addrs| {
                addrs
                    .first()
                    .copied()
                    .ok_or_else(|| NetError::NoAddress(host.clone()))
            });
            let ip = match first {
                Ok(ip) => ip,
                Err(error) => {
                    return Err(UvError::net(&error, "getaddrinfo")
                        .suffix(format!(" {host}"))
                        .hostname(&host)
                        .throw(scope))
                }
            };
            let Some(state) = socket_class::try_state_of(scope, socket)? else {
                return Ok(HandleValue::undefined());
            };
            looked_up_in_use(scope, socket, &state, ip, port)?;
            Ok(HandleValue::undefined())
        },
        lookup_in_use_done,
        referenced,
    )?;
    Ok(())
}

/// The completion of [`lookup_in_use`]: destroy the socket with the lookup's error in the tick
/// queue.
fn lookup_in_use_done(
    scope: &Scope<'_>,
    socket: Object<'_>,
    result: Result<HandleValue<'_>, HandleValue<'_>>,
) -> Result<(), ExnThrown> {
    if let Err(error) = result {
        js::jobs::queue_native_tick(scope, connect_error_tick, socket, &[error])?;
    }
    Ok(())
}

/// The tick callback of [`connect_in_use`], whose payload is the socket and whose argument is
/// the error: destroy the socket with the error, unless it stopped connecting.
fn connect_in_use_tick(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let socket = js::function::cast_payload::<js::Object>(scope, payload);
    if truthy(scope, socket, c"connecting")? {
        Function::call_by_name(scope, socket.handle(), c"destroy", &[args.get(0)])?;
    }
    Ok(js::value::undefined())
}

fn invalid_ip(scope: &Scope<'_>, address: HandleValue<'_>) -> Result<NodeError, ExnThrown> {
    let template = "Invalid IP address: %s".to_jsval_throwing(scope)?;
    let message = crate::inspect::format_current(scope, &[template, address])?;
    Ok(NodeError::new(
        ErrorKind::TypeError,
        "ERR_INVALID_IP_ADDRESS",
        message,
    ))
}

/// The IP address `address` is, if it is a string of one, and its family `family` is 4 or 6.
fn lookup_address(
    scope: &Scope<'_>,
    address: HandleValue<'_>,
    family: HandleValue<'_>,
) -> Option<IpAddr> {
    let family = family.is_number().then(|| family.to_number())?;
    let address = crate::support::rust_string(scope, address)?;
    let ip = address.parse::<IpAddr>().ok()?;
    matches!(family, 4.0 | 6.0).then_some(ip)
}

/// The callback of the `lookup` option, whose payload is an array of the socket and the lookup's
/// ID, and whose arguments are the error and the address and its family, or all addresses: emit
/// `lookup` for each address, and connect to the addresses of family 4 or 6, alternating between
/// the families, starting with the family of the first address. The socket is destroyed with the
/// error, or with `ERR_INVALID_IP_ADDRESS` or `ERR_INVALID_ADDRESS_FAMILY` if no address is valid.
/// A callback without addresses throws a `TypeError`, as in Node.js. The callback is ignored if the
/// socket was destroyed or started another lookup. If the socket was in use when it called
/// `lookup`, the connect fails as [`looked_up_in_use`] describes.
fn lookup_done(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let payload = js::function::cast_payload::<js::Object>(scope, payload);
    let socket = Object::from_jsval_throwing(scope, payload.get_element(scope, 0)?, ())?;
    let id = payload.get_element(scope, 1)?.to_number() as u64;
    let Some(state) = socket_class::try_state_of(scope, socket)? else {
        return Ok(js::value::undefined());
    };
    let pending = {
        let mut data = state.data_mut();
        let current = data.lookup.as_ref().is_some_and(|lookup| lookup.id == id);
        current.then(|| data.lookup.take()).flatten()
    };
    let Some(pending) = pending else {
        return Ok(js::value::undefined());
    };
    let PendingLookup {
        host,
        target,
        all,
        in_use,
        ..
    } = pending;
    let host_value = host.as_str().to_jsval_throwing(scope)?;
    let error = args.get(0);
    // Whether the socket still connects: a `lookup` listener can destroy it.
    let connecting = || -> Result<bool, ExnThrown> {
        if in_use {
            return truthy(scope, socket, c"connecting");
        }
        Ok(state.data().is_connecting(id))
    };
    let fail = |scope: &Scope<'_>, error: HandleValue<'_>| -> Result<Value, ExnThrown> {
        js::jobs::queue_native_tick(scope, connect_error_tick, socket, &[error])?;
        Ok(js::value::undefined())
    };
    let undefined = HandleValue::undefined();
    if !all {
        let (address, family) = (args.get(1), args.get(2));
        crate::events::emit(
            scope,
            socket,
            c"lookup",
            &[error, address, family, host_value],
        )?;
        if !connecting()? {
            return Ok(js::value::undefined());
        }
        if js::conversion::to_boolean(error) {
            return fail(scope, error);
        }
        let Some(ip) = lookup_address(scope, address, family) else {
            let error = invalid_address(scope, address, family, &host, target.port)?;
            let error = error.to_value(scope)?;
            return fail(scope, error);
        };
        if in_use {
            looked_up_in_use(scope, socket, &state, ip, target.port)?;
            return Ok(js::value::undefined());
        }
        connect(scope, socket, &state, host, Some(vec![ip]), target)?;
        return Ok(js::value::undefined());
    }
    if !connecting()? {
        return Ok(js::value::undefined());
    }
    if js::conversion::to_boolean(error) {
        crate::events::emit(
            scope,
            socket,
            c"lookup",
            &[error, undefined, undefined, host_value],
        )?;
        return fail(scope, error);
    }
    let addresses = crate::support::array_elements(scope, args.get(1))?.unwrap_or_default();
    let mut groups: [Vec<IpAddr>; 2] = [Vec::new(), Vec::new()];
    let mut first_family = None;
    let mut first = None;
    for entry in &addresses {
        let entry = Object::from_jsval_throwing(scope, *entry, ())?;
        let address = entry.get_property(scope, c"address")?;
        let family = entry.get_property(scope, c"family")?;
        if first.is_none() {
            first = Some((address, family));
        }
        crate::events::emit(
            scope,
            socket,
            c"lookup",
            &[error, address, family, host_value],
        )?;
        if !connecting()? {
            return Ok(js::value::undefined());
        }
        if let Some(ip) = lookup_address(scope, address, family) {
            let ipv6 = ip.is_ipv6();
            let first_ipv6 = *first_family.get_or_insert(ipv6);
            let group = &mut groups[usize::from(ipv6 != first_ipv6)];
            if !group.contains(&ip) {
                group.push(ip);
            }
        }
    }
    if groups[0].is_empty() && groups[1].is_empty() {
        let Some((address, family)) = first else {
            let message = "Cannot destructure property 'address' of 'addresses[0]' as it is \
                           undefined.";
            return Err(js::error::TypeError(message.into()).throw(scope));
        };
        let error = invalid_address(scope, address, family, &host, target.port)?;
        let error = error.to_value(scope)?;
        return fail(scope, error);
    }
    let [preferred, other] = groups;
    let mut addrs = Vec::with_capacity(preferred.len() + other.len());
    for index in 0..preferred.len().max(other.len()) {
        addrs.extend(preferred.get(index));
        addrs.extend(other.get(index));
    }
    if let (true, Some(ip)) = (in_use, addrs.first()) {
        looked_up_in_use(scope, socket, &state, *ip, target.port)?;
        return Ok(js::value::undefined());
    }
    connect(scope, socket, &state, host, Some(addrs), target)?;
    Ok(js::value::undefined())
}

/// The error for an address the `lookup` option gave for `host` and `port`:
/// `ERR_INVALID_IP_ADDRESS` unless `address` is an IP address string, and
/// `ERR_INVALID_ADDRESS_FAMILY` for its family `family` otherwise.
fn invalid_address(
    scope: &Scope<'_>,
    address: HandleValue<'_>,
    family: HandleValue<'_>,
    host: &str,
    port: u16,
) -> Result<NodeError, ExnThrown> {
    let valid_ip = crate::support::rust_string(scope, address)
        .is_some_and(|address| address.parse::<IpAddr>().is_ok());
    if !valid_ip {
        return invalid_ip(scope, address);
    }
    let args = [
        "Invalid address family: %s %s:%s".to_jsval_throwing(scope)?,
        family,
        host.to_jsval_throwing(scope)?,
        f64::from(port).to_jsval_throwing(scope)?,
    ];
    let message = crate::inspect::format_current(scope, &args)?;
    Ok(NodeError::new(
        ErrorKind::RangeError,
        "ERR_INVALID_ADDRESS_FAMILY",
        message,
    ))
}

/// The completion of a read: push the `Buffer` read, or `null` at the end, or destroy the socket
/// with the error. `false` means that the connection stopped delivering bytes, and the next read
/// is started to get its outcome.
fn read_done(
    scope: &Scope<'_>,
    socket: Object<'_>,
    result: Result<HandleValue<'_>, HandleValue<'_>>,
) -> Result<(), ExnThrown> {
    let chunk = match result {
        Ok(chunk) => chunk,
        Err(error) => {
            Function::call_by_name(scope, socket.handle(), c"destroy", &[error])?;
            return Ok(());
        }
    };
    let state = socket_class::try_state_of(scope, socket)?;
    if state.as_ref().is_some_and(|state| state.data().read_guard) {
        Function::call_by_name(scope, socket.handle(), c"destroy", js::function::EmptyArgs)?;
        return Ok(());
    }
    if chunk.is_boolean() {
        if let Some(state) = &state {
            start_read(scope, socket, state)?;
        }
        return Ok(());
    }
    if let Some(state) = state.as_ref().filter(|_| chunk.is_object()) {
        touch(scope, socket, state)?;
    }
    Function::call_by_name(scope, socket.handle(), c"push", &[chunk])?;
    if chunk.is_null() {
        // Reading after the end emits `end` even without a consumer.
        let zero = scope.root_value(js::value::from_f64(0.0));
        Function::call_by_name(scope, socket.handle(), c"read", &[zero])?;
    }
    Ok(())
}

/// The state shared by the reads of a connection, from a `_read` until the delivery of the end of
/// the connection, of an error, or of a result that no `_read` followed: a future reads the
/// connection whenever a `_read` asked for more bytes, and a [`ReadDelivery`] task delivers each
/// result. The future and the task are created once for all of these reads, and the task is
/// queued again for each result.
pub(crate) struct ReadPump {
    /// Whether a `_read` asked for more bytes since the last result was delivered.
    demand: Cell<bool>,
    /// Whether a result waits for its delivery.
    delivering: Cell<bool>,
    /// The result waiting for its delivery.
    result: RefCell<Option<Result<Incoming, ReadError>>>,
    /// The waker of the future, while it waits for a delivery.
    waker: RefCell<Option<Waker>>,
    /// The delivery task, while it isn't queued.
    task: RefCell<Option<Box<ReadDelivery>>>,
    /// The async context current when the reads started, in which each result is delivered.
    context: js::async_context::Snapshot,
}

impl ReadPump {
    /// Ask for more bytes.
    fn demand(&self) {
        self.demand.set(true);
        self.wake();
    }

    fn wake(&self) {
        if let Some(waker) = self.waker.borrow_mut().take() {
            waker.wake();
        }
    }

    /// Queue the delivery of `result`. Returns `false`, keeping the result, if the task can't be
    /// queued because no event loop is active.
    fn deliver(&self, result: Result<Incoming, ReadError>) -> bool {
        *self.result.borrow_mut() = Some(result);
        let Some(task) = self.task.borrow_mut().take() else {
            return false;
        };
        // The task runs in the async context in which the reads started.
        let previous = self.context.clone().enter();
        let queued = core_runtime::event_loop::with_active_event_loop(|event_loop| {
            event_loop.queue_ready(task);
        });
        previous.enter();
        self.delivering.set(queued.is_some());
        queued.is_some()
    }

    /// Wait until the result queued last was delivered, and return whether a `_read` asked for
    /// more bytes since.
    async fn delivered(&self) -> bool {
        std::future::poll_fn(|cx| {
            if self.delivering.get() {
                *self.waker.borrow_mut() = Some(cx.waker().clone());
                return Poll::Pending;
            }
            Poll::Ready(self.demand.get())
        })
        .await
    }
}

/// The task that delivers the results of the reads of a [`ReadPump`] to its socket.
pub(crate) struct ReadDelivery {
    socket: js::gc::handle::RootedHeap<js::object::Object>,
    pump: Weak<ReadPump>,
}

impl core_runtime::event_loop::Task for ReadDelivery {
    fn kind(&self) -> &'static str {
        "socket read"
    }

    fn run(
        self: Box<Self>,
        scope: &Scope<'_>,
        _id: core_runtime::event_loop::TaskId,
    ) -> Result<(), ExnThrown> {
        let Some(pump) = self.pump.upgrade() else {
            return Ok(());
        };
        let socket = self.socket.get(scope);
        let result = pump.result.borrow_mut().take();
        *pump.task.borrow_mut() = Some(self);
        let bytes = matches!(
            result,
            Some(Ok(
                Incoming::Bytes(Received::Bytes(_)) | Incoming::Response(_)
            ))
        );
        let delivered = match result {
            Some(result) => received(scope, socket, Some(&pump), result),
            None => Ok(()),
        };
        if bytes && delivered.is_err() {
            // As in Node.js, an exception thrown by a listener doesn't stop the reads.
            pump.demand.set(true);
        }
        pump.delivering.set(false);
        pump.wake();
        delivered
    }
}

/// Deliver `result`, a result of the reads of `pump`, to `socket`, unless the socket stopped
/// using `pump`: count the bytes read, and push them, as [`read_done`] does, give them to the
/// callback of the `onread` option, or give a part of a response to its request. `None` for `pump`
/// delivers the result of reads that ended while the socket used them.
fn received(
    scope: &Scope<'_>,
    socket: Object<'_>,
    pump: Option<&Rc<ReadPump>>,
    result: Result<Incoming, ReadError>,
) -> Result<(), ExnThrown> {
    let Some(state) = socket_class::try_state_of(scope, socket)? else {
        return Ok(());
    };
    let mut part = None;
    let mut result = match result {
        Ok(Incoming::Bytes(received)) => Ok(received),
        Ok(Incoming::Response(response)) => {
            part = Some(response);
            Ok(Received::Bytes(Vec::new()))
        }
        Err(error) => Err(error),
    };
    let secure;
    {
        let mut data = state.data_mut();
        let read = match (&result, &part) {
            (_, Some(part)) => part.wire_length() as f64,
            (Ok(Received::Bytes(bytes)), None) => bytes.len() as f64,
            _ => 0.0,
        };
        match &mut data.link {
            Link::Tcp(tcp) | Link::Pipe(tcp)
                if pump.is_none_or(|pump| {
                    tcp.pump.as_ref().is_some_and(|own| Rc::ptr_eq(own, pump))
                }) =>
            {
                tcp.stopped |= matches!(result, Ok(Received::Stopped));
                secure = tcp.secure;
            }
            _ => return Ok(()),
        }
        data.bytes_read += read;
    }
    if secure {
        if let Err(ReadError::Tls(error)) = &result {
            return crate::tls::socket::session_failed(scope, socket, error);
        }
        crate::tls::socket::session_changed(scope, socket)?;
        if matches!(&result, Ok(Received::Bytes(bytes)) if bytes.is_empty()) {
            // The peer sent no data.
            return start_read(scope, socket, &state);
        }
    }
    let consumer = state.data().consumer.get(scope);
    if let Some(session) = consumer {
        if let Ok(Received::Bytes(bytes)) = &mut result {
            let bytes = std::mem::take(bytes);
            touch(scope, socket, &state)?;
            if crate::http2::received(scope, session, bytes, true)? {
                start_read(scope, socket, &state)?;
            }
            return Ok(());
        }
    }
    if let Some(part) = part {
        if let Some((request, parser)) = part_receiver(scope, socket, &state, &part)? {
            return receive_part(scope, socket, &state, request, parser, part);
        }
        let bytes = crate::http::client_socket::part_bytes(scope, socket, part)?;
        result = Ok(Received::Bytes(bytes));
    }
    let onread = {
        let mut data = state.data_mut();
        let guarded = data.read_guard;
        match (&mut data.onread, &result) {
            (Some(onread), Ok(Received::Bytes(bytes))) if !guarded => {
                onread.waiting.extend(bytes);
                true
            }
            _ => false,
        }
    };
    if onread {
        touch(scope, socket, &state)?;
        return run_onread(scope, socket, &state);
    }
    let chunk = match result {
        Ok(Received::Bytes(bytes)) => Ok(buffer_from_vec(scope, bytes)?.to_jsval_throwing(scope)?),
        Ok(Received::End) => Ok(HandleValue::null()),
        Ok(Received::Stopped) => Ok(scope.root_value(js::value::from_bool(false))),
        Err(error) => {
            let _ = error.throw(scope);
            Err(js::exception::take_pending(scope).ok_or(ExnThrown)?)
        }
    };
    read_done(scope, socket, chunk)
}

/// Whether no method of `socket` in `methods` was replaced with one that doesn't run the native
/// function given for it.
fn has_own_methods(
    scope: &Scope<'_>,
    socket: Object<'_>,
    methods: &[(&'static std::ffi::CStr, NativeMethod)],
) -> Result<bool, ExnThrown> {
    for (name, native) in methods {
        if Function::replaced_method(scope, socket.handle(), name, *native)?.is_some() {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Whether `stream` is a socket whose `write` wasn't replaced.
pub(crate) fn has_own_write(scope: &Scope<'_>, stream: Object<'_>) -> Result<bool, ExnThrown> {
    let write = crate::stream::writable_class::natives::write;
    Ok(socket_class::try_state_of(scope, stream)?.is_some()
        && has_own_methods(scope, stream, &[(c"write", write)])?)
}

/// Whether `stream` is a socket whose buffered writes can be written with [`write_bytes`]: neither
/// of the methods that would get them was replaced.
pub(crate) fn takes_bytes(scope: &Scope<'_>, stream: Object<'_>) -> Result<bool, ExnThrown> {
    let methods = [
        (c"_write", socket_class::natives::write_impl as NativeMethod),
        (c"_writev", socket_class::natives::writev_impl),
    ];
    Ok(socket_class::try_state_of(scope, stream)?.is_some()
        && has_own_methods(scope, stream, &methods)?)
}

/// Write `bytes` to `socket`, as its `_write` writes a `Buffer` of them.
pub(crate) fn write_bytes(
    scope: &Scope<'_>,
    socket: Object<'_>,
    bytes: Vec<u8>,
    callback: HandleValue<'_>,
) -> Result<(), ExnThrown> {
    write_chunk(scope, socket, Chunk::Bytes(bytes), callback)
}

/// Append the bytes of `chunk`, a buffered write with `encoding`, to `bytes`. Other values than
/// strings and views have none.
pub(crate) fn append_chunk(
    scope: &Scope<'_>,
    bytes: &mut Vec<u8>,
    chunk: HandleValue<'_>,
    encoding: HandleValue<'_>,
) -> Result<(), Thrown> {
    let mut append = |chunk: &[u8]| js::typedarray::try_append(bytes, chunk);
    let appended = match js::ArrayBufferView::from_value(scope, chunk) {
        Some(view) => view.with_bytes(append),
        None => match chunk_bytes(scope, chunk, Some(encoding))? {
            Some((chunk, _)) => append(&chunk),
            None => Ok(()),
        },
    };
    Ok(appended.map_err(|_| OutOfMemory.throw(scope))?)
}

/// The request and the parser that get `part`, a part of a response `socket` received, or `None` if
/// something else can observe the bytes the socket reads: a listener, the socket's buffer, a
/// replaced method or a domain.
fn part_receiver<'s>(
    scope: &'s Scope<'_>,
    socket: Object<'_>,
    state: &SocketState<'_>,
    part: &ResponsePart,
) -> Result<Option<(Object<'s>, ParserHandle<'s>)>, ExnThrown> {
    let flows = {
        let data = state.data();
        !data.read_guard
            && data.onread.is_none()
            && data.parent.own_readable().is_some_and(|readable| {
                readable.flowing == Some(true)
                    && readable.length == 0.0
                    && readable.decoder.is_none()
                    && readable.errored.is_none()
                    && readable.flags.contains(R::CONSTRUCTED | R::DATA_LISTENING)
                    && !readable.flags.intersects(
                        R::SYNC | R::ENDED | R::DESTROYED | R::OBJECT_MODE | R::READABLE_LISTENING,
                    )
            })
    };
    if !flows || crate::domain::in_use() {
        return Ok(None);
    }
    let methods = [
        (
            c"emit",
            crate::events::event_emitter::natives::emit as NativeMethod,
        ),
        (c"push", crate::stream::readable_class::natives::push),
    ];
    if !has_own_methods(scope, socket, &methods)? {
        return Ok(None);
    }
    crate::http::client_socket::part_receiver(scope, socket, part)
}

/// Give `part`, a part of the response to `request`, to `parser`, as the `data` listener of
/// `socket` would get its bytes, and read the next one unless that paused the socket.
fn receive_part(
    scope: &Scope<'_>,
    socket: Object<'_>,
    state: &SocketState<'_>,
    request: Object<'_>,
    parser: ParserHandle<'_>,
    part: ResponsePart,
) -> Result<(), ExnThrown> {
    touch(scope, socket, state)?;
    if let Some(readable) = &mut state.data_mut().parent.readable {
        readable.flags.remove(R::READING);
        readable.flags.insert(R::DATA_EMITTED);
    }
    crate::http::client_socket::receive_part(scope, socket, request, parser, part)?;
    let reads = state
        .data_mut()
        .parent
        .readable
        .as_mut()
        .is_some_and(|readable| {
            let reads = readable.flowing == Some(true)
                && !readable
                    .flags
                    .intersects(R::READING | R::ENDED | R::DESTROYED);
            readable
                .flags
                .set(R::READING, readable.flags.contains(R::READING) || reads);
            reads
        });
    if reads {
        start_read(scope, socket, state)?;
    }
    Ok(())
}

/// Give the waiting bytes of the `onread` option of `socket` to its callback, one buffer at a time
/// as Node.js's `onStreamRead` does, until the callback or `pause` stops the reads, and then read
/// the next bytes. An exception thrown by the callback is uncaught, and doesn't stop the reads. An
/// empty buffer destroys the socket with `ENOBUFS`.
fn run_onread(
    scope: &Scope<'_>,
    socket: Object<'_>,
    state: &SocketState<'_>,
) -> Result<(), ExnThrown> {
    loop {
        // The scope of the iteration frees its roots.
        let scope = &scope.inner_scope();
        let destroyed = state.destroyed(scope);
        let (piece, buffer, callback, next_buffer) = {
            let mut data = state.data_mut();
            let Some(onread) = data.onread.as_mut().filter(|onread| onread.reading) else {
                return Ok(());
            };
            if destroyed {
                onread.waiting.clear();
                return Ok(());
            }
            if onread.waiting.is_empty() {
                break;
            }
            let buffer = onread.buffer.get(scope);
            let size = js::ArrayBufferView::from_value(scope, buffer)
                .map_or(onread.waiting.len(), |view| view.byte_length());
            let count = size.min(onread.waiting.len());
            let piece: Vec<u8> = onread.waiting.drain(..count).collect();
            let next_buffer = onread.next_buffer.get(scope);
            (piece, buffer, onread.callback.get(scope), next_buffer)
        };
        if piece.is_empty() {
            let error = UvError::net_code("ENOBUFS", "read").into_value(scope)?;
            Function::call_by_name(scope, socket.handle(), c"destroy", &[error])?;
            return Ok(());
        }
        if let Some(view) = js::ArrayBufferView::from_value(scope, buffer) {
            view.with_bytes_mut(|bytes| bytes[..piece.len()].copy_from_slice(&piece));
        }
        let call = || -> Result<(), ExnThrown> {
            let count = scope.root_value(js::value::from_f64(piece.len() as f64));
            let more = Function::call(scope, socket, callback, &[count, buffer])?;
            if more.is_boolean() && !more.to_boolean() {
                if let Some(onread) = &mut state.data_mut().onread {
                    onread.reading = false;
                }
            }
            match next_buffer {
                Some(next_buffer) => fill_onread_buffer(scope, state, next_buffer),
                None => Ok(()),
            }
        };
        if call().is_err() {
            if !js::exception::is_pending(scope) {
                return Err(ExnThrown);
            }
            core_runtime::event_loop::handle_and_clear_exception(scope);
            if core_runtime::event_loop::is_terminated() {
                return Ok(());
            }
        }
    }
    start_read(scope, socket, state)
}

/// Make the value that `next_buffer`, the `buffer` function of an `onread` option, returns the
/// buffer of the next bytes, if it is a `Uint8Array`.
fn fill_onread_buffer(
    scope: &Scope<'_>,
    state: &SocketState<'_>,
    next_buffer: Object<'_>,
) -> Result<(), ExnThrown> {
    let buffer = Function::call(
        scope,
        HandleValue::undefined(),
        next_buffer,
        js::function::EmptyArgs,
    )?;
    if crate::util::types::is_uint8_array(scope, buffer) {
        if let Some(onread) = &mut state.data_mut().onread {
            onread.buffer.set(buffer.get());
        }
    }
    Ok(())
}

/// The tick callback whose payload is a socket: give its waiting bytes to the callback of its
/// `onread` option.
fn onread_tick(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let socket = js::function::cast_payload::<js::Object>(scope, payload);
    let state = socket_class::state_of(scope, socket)?;
    run_onread(scope, socket, &state)?;
    Ok(js::value::undefined())
}

/// Let the callback of the `onread` option of `socket` get bytes again, if it stopped the reads or
/// they didn't start yet, and read the next bytes once it got the waiting ones, as Node.js's
/// `resume` and `read` do. Does nothing without a connection or an `onread` option.
fn resume_onread(
    scope: &Scope<'_>,
    socket: Object<'_>,
    state: &SocketState<'_>,
) -> Result<(), ExnThrown> {
    let waiting = {
        let mut data = state.data_mut();
        if !matches!(data.link, Link::Tcp(_) | Link::Pipe(_)) {
            return Ok(());
        }
        let Some(onread) = data.onread.as_mut().filter(|onread| !onread.reading) else {
            return Ok(());
        };
        onread.reading = true;
        !onread.waiting.is_empty()
    };
    if waiting {
        js::jobs::queue_native_tick(scope, onread_tick, socket, &[])
    } else {
        start_read(scope, socket, state)
    }
}

/// Store the `onread` option of `options` in `state`, if it is an object with a `Uint8Array` or a
/// function as its `buffer` and a function as its `callback`. As in Node.js, other values have no
/// effect.
fn store_onread(
    scope: &Scope<'_>,
    state: &SocketState<'_>,
    options: Object<'_>,
) -> Result<(), ExnThrown> {
    let Ok(onread) = Object::from_value(scope, options.get_property(scope, c"onread")?) else {
        return Ok(());
    };
    let buffer = onread.get_property(scope, c"buffer")?;
    let callback = onread.get_property(scope, c"callback")?;
    let next_buffer = Object::from_value(scope, buffer)
        .ok()
        .filter(|buffer| buffer.is_callable());
    if !js::function::is_callable(callback)
        || (next_buffer.is_none() && !crate::util::types::is_uint8_array(scope, buffer))
    {
        return Ok(());
    }
    state.data_mut().onread = Some(OnRead {
        buffer: match next_buffer {
            Some(_) => Heap::from(js::value::from_bool(true)),
            None => Heap::from(buffer.get()),
        },
        next_buffer: next_buffer.map(Heap::from),
        callback: Heap::from(callback.get()),
        waiting: VecDeque::new(),
        reading: false,
    });
    Ok(())
}

/// Read the response of `exchange` from the connection of `socket`, whose previous response is
/// complete. Does nothing for `None`.
fn read_exchange(
    scope: &Scope<'_>,
    socket: Object<'_>,
    state: &SocketState<'_>,
    exchange: Option<Exchange>,
) -> Result<(), ExnThrown> {
    let Some(exchange) = exchange else {
        return Ok(());
    };
    {
        let mut data = state.data_mut();
        let Link::Tcp(tcp) = &mut data.link else {
            return Ok(());
        };
        tcp.reader = Some(LinkReader::Http(Box::new(exchange)));
        tcp.pump = None;
        tcp.cancel_read = None;
        data.read_pending = false;
    }
    start_read(scope, socket, state)
}

/// Read the next bytes of the connection of `socket`: ask the [`ReadPump`] of the connection for
/// more bytes, or start one, which holds the connection's reading half until its reads end. Without
/// a reading half, only `read_pending` is set.
fn start_read(
    scope: &Scope<'_>,
    socket: Object<'_>,
    state: &SocketState<'_>,
) -> Result<(), ExnThrown> {
    if state.data().securing {
        state.data_mut().read_pending = true;
        return Ok(());
    }
    let reader = match &mut state.data_mut().link {
        Link::Tcp(tcp) | Link::Pipe(tcp) => {
            if let Some(pump) = &tcp.pump {
                pump.demand();
                return Ok(());
            }
            tcp.reader.take()
        }
        _ => None,
    };
    let Some(mut reader) = reader else {
        state.data_mut().read_pending = true;
        return Ok(());
    };
    let pump = Rc::new(ReadPump {
        demand: Cell::new(true),
        delivering: Cell::new(false),
        result: RefCell::new(None),
        waker: RefCell::new(None),
        task: RefCell::new(None),
        context: js::async_context::Snapshot::capture(),
    });
    *pump.task.borrow_mut() = Some(Box::new(ReadDelivery {
        socket: js::gc::handle::RootedHeap::new(socket),
        pump: Rc::downgrade(&pump),
    }));
    let reads = Rc::clone(&pump);
    let referenced = state.data().referenced.clone();
    let guard = AbandonGuard::new(state);
    let canceller = spawn_cancellable_with_ref(
        scope,
        socket,
        |mut cancelled| async move {
            let pump = reads;
            // The result that couldn't be queued for delivery.
            let mut undelivered = None;
            let mut stopped = false;
            loop {
                // The cancellation is polled first, so a cancelled read doesn't take bytes out of
                // the connection.
                let read = futures_lite::future::or(
                    async {
                        let _ = (&mut cancelled).await;
                        None
                    },
                    async { Some(reader.receive().await) },
                )
                .await;
                let Some(result) = read else {
                    stopped = true;
                    break;
                };
                pump.demand.set(false);
                let last = matches!(result, Ok(Incoming::Bytes(Received::End)) | Err(_));
                if !pump.deliver(result) {
                    undelivered = pump.result.borrow_mut().take();
                    break;
                }
                // A result read before a cancellation is still delivered.
                let demanded = pump.delivered().await;
                if !matches!(cancelled.try_recv(), Ok(None)) {
                    stopped = true;
                    break;
                }
                if last || !demanded || reader.is_done() {
                    break;
                }
            }
            guard.disarm();
            Some((reader, pump, undelivered, stopped))
        },
        |scope, socket, (reader, pump, undelivered, stopped)| {
            let Some(state) = socket_class::try_state_of(scope, socket)? else {
                return Ok(HandleValue::undefined());
            };
            let owned = {
                let mut data = state.data_mut();
                let reset = data.reset;
                match &mut data.link {
                    Link::Tcp(tcp) | Link::Pipe(tcp)
                        if tcp.pump.as_ref().is_some_and(|own| Rc::ptr_eq(own, &pump)) =>
                    {
                        tcp.reader = (!reader.is_done()).then_some(reader);
                        tcp.cancel_read = None;
                        tcp.pump = None;
                        true
                    }
                    _ => {
                        if reset {
                            reader.reset_on_close();
                        }
                        false
                    }
                }
            };
            if !owned {
                return Ok(HandleValue::undefined());
            }
            if let Some(result) = undelivered {
                received(scope, socket, None, result)?;
            } else if offer_link(scope, &state)? {
                // A TLS socket takes the connection.
            } else if pump.demand.get() && !stopped {
                // A `_read` came after the reads ended.
                start_read(scope, socket, &state)?;
            }
            Ok(HandleValue::undefined())
        },
        |_, _, _| Ok(()),
        referenced,
    )?;
    if let Link::Tcp(tcp) | Link::Pipe(tcp) = &mut state.data_mut().link {
        tcp.cancel_read = Some(canceller);
        tcp.pump = Some(pump);
    }
    Ok(())
}

/// The completion of a write or shutdown: restart the idle timer after a write, and call the
/// callback, with the error if a write failed. A cancelled write or shutdown, which gives `undefined`,
/// doesn't call the callback.
fn write_done(
    scope: &Scope<'_>,
    socket: Object<'_>,
    result: Result<HandleValue<'_>, HandleValue<'_>>,
) -> Result<(), ExnThrown> {
    if result.is_ok_and(|wrote| wrote.is_undefined()) {
        return Ok(());
    }
    let Some(state) = socket_class::try_state_of(scope, socket)? else {
        return Ok(());
    };
    let callback = {
        let mut data = state.data_mut();
        let callback = data
            .write_callback
            .as_ref()
            .map(|callback| callback.get(scope));
        data.write_callback = None;
        callback
    };
    let Some(callback) = callback else {
        return Ok(());
    };
    match result {
        Ok(wrote) => {
            if wrote.is_boolean() && wrote.to_boolean() {
                touch(scope, socket, &state)?;
            }
            Function::call(
                scope,
                HandleValue::undefined(),
                callback,
                js::function::EmptyArgs,
            )?;
        }
        Err(error) => {
            Function::call(scope, HandleValue::undefined(), callback, &[error])?;
        }
    }
    Ok(())
}

/// Call `callback` with `ERR_SOCKET_CLOSED`.
fn socket_closed(scope: &Scope<'_>, callback: HandleValue<'_>) -> Result<(), ExnThrown> {
    let error = NodeError::new(ErrorKind::Error, "ERR_SOCKET_CLOSED", "Socket is closed")
        .to_value(scope)?;
    Function::call(scope, HandleValue::undefined(), callback, &[error])?;
    Ok(())
}

/// Write `chunk` to the connection of `socket`, or shut its sending side down for `None`, and call
/// `callback` once done. The bytes the connection takes without waiting are written at once, and
/// `callback` is called before this returns if that is all of them.
fn write_or_shutdown(
    scope: &Scope<'_>,
    socket: Object<'_>,
    state: &SocketState<'_>,
    chunk: Option<Chunk<'_>>,
    callback: HandleValue<'_>,
) -> Result<(), ExnThrown> {
    let length = chunk.as_ref().map_or(0, Chunk::len);
    let bytes = match chunk {
        Some(chunk) if chunk.len() > 0 => {
            let unwritten = match &mut state.data_mut().link {
                Link::Tcp(TcpLink {
                    writer: Some(writer),
                    ..
                })
                | Link::Pipe(TcpLink {
                    writer: Some(writer),
                    ..
                }) => {
                    let unwritten = match chunk {
                        Chunk::Bytes(bytes) => Some(writer.try_write(bytes)),
                        Chunk::View(view) => writer.try_write_view(view),
                    };
                    Some((unwritten, writer.take_exchange(), writer.has_pending()))
                }
                _ => None,
            };
            let Some((unwritten, exchange, pending)) = unwritten else {
                return socket_closed(scope, callback);
            };
            read_exchange(scope, socket, state, exchange)?;
            let Some(unwritten) = unwritten else {
                return Err(OutOfMemory.throw(scope));
            };
            touch(scope, socket, state)?;
            if unwritten.is_empty() && !pending {
                Function::call(
                    scope,
                    HandleValue::undefined(),
                    callback,
                    js::function::EmptyArgs,
                )?;
                return Ok(());
            }
            Some(unwritten)
        }
        Some(chunk) => Some(chunk.into_bytes(scope)?),
        None => None,
    };
    let writer = match &mut state.data_mut().link {
        Link::Tcp(tcp) | Link::Pipe(tcp) => tcp.writer.take(),
        _ => None,
    };
    let Some(mut writer) = writer else {
        return socket_closed(scope, callback);
    };
    let shutdown = bytes.is_none();
    let sent = Rc::new(Cell::new(
        length - bytes.as_ref().map_or(length, |unwritten| unwritten.len()),
    ));
    let progress = (!shutdown).then(|| WriteProgress {
        sent: Rc::clone(&sent),
        seen: 0,
    });
    let referenced = {
        let mut data = state.data_mut();
        data.write_callback = Some(Heap::from(callback.get()));
        data.referenced.clone()
    };
    let guard = AbandonGuard::new(state);
    let canceller = spawn_cancellable_with_ref(
        scope,
        socket,
        |cancelled| async move {
            let operation = async {
                match bytes {
                    Some(bytes) => writer.write(&bytes, &sent).await,
                    None => writer.shutdown().await,
                }
            };
            let result = until_cancelled(cancelled, operation).await;
            guard.disarm();
            Some((writer, result))
        },
        move |scope, socket, (writer, result)| {
            let state = socket_class::try_state_of(scope, socket)?;
            let Some(result) = result else {
                // The socket was destroyed.
                if state.is_some_and(|state| state.data().reset) {
                    writer.close_with_reset();
                }
                return Ok(HandleValue::undefined());
            };
            if let Some(state) = state {
                let exchange = writer.take_exchange();
                if let Link::Tcp(tcp) | Link::Pipe(tcp) = &mut state.data_mut().link {
                    tcp.writer = Some(writer);
                    tcp.cancel_write = None;
                    tcp.progress = None;
                }
                read_exchange(scope, socket, &state, exchange)?;
                offer_link(scope, &state)?;
            }
            // The error of a shutdown, such as one that the peer's own end caused, isn't reported, as
            // in Node.js's `afterShutdown`.
            if !shutdown {
                result.map_err(|error| UvError::net(&error, "write").throw(scope))?;
            }
            Ok(scope.root_value(js::value::from_bool(!shutdown)))
        },
        write_done,
        referenced,
    )?;
    if let Link::Tcp(tcp) | Link::Pipe(tcp) = &mut state.data_mut().link {
        tcp.cancel_write = Some(canceller);
        tcp.progress = progress;
    }
    Ok(())
}

/// Send the request whose bytes are `chunks`, each a `Uint8Array` with the callback of its write,
/// through the connection of `socket` to the host's HTTP client, as writing them would. Returns
/// `false` without sending it if the bytes have to be written: the socket isn't ready for a write,
/// a method that gets the bytes was replaced, or the bytes aren't one request whose body has a
/// `Content-Length`.
pub(crate) fn write_request(
    scope: &Scope<'_>,
    socket: Object<'_>,
    chunks: &[(Object<'_>, HandleValue<'_>)],
) -> Result<bool, ExnThrown> {
    let Some(state) = socket_class::try_state_of(scope, socket)? else {
        return Ok(false);
    };
    let ready = {
        let data = state.data();
        let idle = matches!(
            &data.link,
            Link::Tcp(TcpLink {
                writer: Some(LinkWriter::Http(writer)),
                ..
            }) if writer.is_idle()
        );
        idle && !data.abandoned.get()
            && data.parent.own_writable().is_some_and(|writable| {
                writable.length == 0.0
                    && writable.corked == 0.0
                    && writable.buffered.is_empty()
                    && writable.errored.is_none()
                    && writable.flags.contains(W::CONSTRUCTED)
                    && !writable.flags.intersects(
                        W::ENDING | W::ENDED | W::DESTROYED | W::WRITING | W::NEED_DRAIN,
                    )
            })
    };
    if !ready || !has_own_write(scope, socket)? || !takes_bytes(scope, socket)? {
        return Ok(false);
    }
    let views: Option<Vec<_>> = chunks
        .iter()
        .map(|(chunk, _)| js::ArrayBufferView::from_object(*chunk))
        .collect();
    let Some((first, rest)) = views.as_deref().and_then(|views| views.split_first()) else {
        return Ok(false);
    };
    let length = first.byte_length() + rest.iter().map(|view| view.byte_length()).sum::<usize>();
    let Some(head) = first.with_bytes(|bytes| RequestHead::parse(bytes, length)) else {
        return Ok(false);
    };
    let mut body = Vec::new();
    if body.try_reserve_exact(length - head.length()).is_err() {
        return Err(OutOfMemory.throw(scope));
    }
    first.with_bytes(|bytes| body.extend_from_slice(&bytes[head.length()..]));
    for view in rest {
        view.with_bytes(|bytes| body.extend_from_slice(bytes));
    }
    let exchange = {
        let mut data = state.data_mut();
        data.bytes_dispatched += length as f64;
        match &mut data.link {
            Link::Tcp(TcpLink {
                writer: Some(LinkWriter::Http(writer)),
                ..
            }) => writer.send_request(head, body),
            _ => None,
        }
    };
    read_exchange(scope, socket, &state, exchange)?;
    touch(scope, socket, &state)?;
    let callbacks: Vec<_> = chunks.iter().map(|(_, callback)| *callback).collect();
    crate::stream::complete_writes(scope, socket, &callbacks)?;
    Ok(true)
}

/// Write `chunk` to `socket`, once it is connected, and call `callback` once done. If the event loop
/// that ran the socket's operations was dropped, `callback` is called with an `ECONNRESET` error,
/// which destroys the socket.
fn write_chunk(
    scope: &Scope<'_>,
    socket: Object<'_>,
    chunk: Chunk<'_>,
    callback: HandleValue<'_>,
) -> Result<(), ExnThrown> {
    let state = socket_class::state_of(scope, socket)?;
    if state.data().abandoned.get() {
        let error = UvError::net_code("ECONNRESET", "write").into_value(scope)?;
        Function::call(scope, HandleValue::undefined(), callback, &[error])?;
        return Ok(());
    }
    state.data_mut().bytes_dispatched += chunk.len() as f64;
    if !waits_for_connection(&state) {
        return write_or_shutdown(scope, socket, &state, Some(chunk), callback);
    }
    let bytes = chunk.into_bytes(scope)?;
    match defer_until_connected(&state, Some(bytes), callback) {
        Ok(()) => {
            // As in Node.js's `_writeGeneric`, a `close` before the connect calls the callback.
            let on_close = Function::new_callback(scope, c"onClose", 0, closed_early, callback)?;
            crate::events::listen(scope, socket, c"once", c"close", *on_close)?;
            if let Some(deferred) = state.data_mut().deferred.as_mut() {
                deferred.on_close = Some(Heap::from(*on_close));
            }
            start_securing(scope, socket, &state)
        }
        Err(bytes) => write_or_shutdown(scope, socket, &state, bytes.map(Chunk::Bytes), callback),
    }
}

/// Start the TLS handshake of `socket` for a write or shutdown that waits for it, if it didn't
/// start yet.
fn start_securing(
    scope: &Scope<'_>,
    socket: Object<'_>,
    state: &SocketState<'_>,
) -> Result<(), ExnThrown> {
    let securing = state.data().securing;
    if securing {
        crate::tls::socket::start(scope, socket)?;
    }
    Ok(())
}

/// Whether the writes of the socket of `state` wait for its connect or its TLS handshake.
fn waits_for_connection(state: &SocketState<'_>) -> bool {
    let data = state.data();
    data.securing || matches!(data.link, Link::Connecting(_))
}

/// Keep the write of `bytes`, or the shutdown for `None`, until the connect or TLS handshake in
/// progress completes. Returns `bytes` as the error if there is none.
fn defer_until_connected(
    state: &SocketState<'_>,
    bytes: Option<Vec<u8>>,
    callback: HandleValue<'_>,
) -> Result<(), Option<Vec<u8>>> {
    if !waits_for_connection(state) {
        return Err(bytes);
    }
    let mut data = state.data_mut();
    data.deferred = Some(DeferredWrite {
        bytes,
        callback: Heap::from(callback.get()),
        on_close: None,
    });
    Ok(())
}

/// The `close` listener of a socket with a write waiting for the connect, whose payload is the
/// write's callback: call it with `ERR_SOCKET_CLOSED_BEFORE_CONNECTION`.
fn closed_early(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    callback: HandleValue,
) -> Result<Value, ExnThrown> {
    closed_before_connection(scope, callback)?;
    Ok(js::value::undefined())
}

/// Call `callback` with `ERR_SOCKET_CLOSED_BEFORE_CONNECTION`.
fn closed_before_connection(scope: &Scope<'_>, callback: HandleValue<'_>) -> Result<(), ExnThrown> {
    let closed = NodeError::new(
        ErrorKind::Error,
        "ERR_SOCKET_CLOSED_BEFORE_CONNECTION",
        "Socket closed before the connection was established",
    )
    .to_value(scope)?;
    Function::call(scope, HandleValue::undefined(), callback, &[closed])?;
    Ok(())
}

/// The callback of the timer that emits `close` on a destroyed socket, whose `this` is the
/// socket and whose arguments are those of `close`.
fn emit_close(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let socket = crate::support::this_object(scope, &args)?;
    let close: Vec<HandleValue<'_>> = args.rest(0);
    crate::events::emit(scope, socket, c"close", &close)?;
    Ok(js::value::undefined())
}

/// The `end` listener of a socket, whose `this` is the socket, as Node.js's
/// `onReadableStreamEnd`: unless the socket allows half-open connections, its `write` becomes
/// [`write_after_fin`].
fn on_readable_stream_end(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let socket = crate::support::this_object(scope, &args)?;
    if !js::conversion::to_boolean(socket.get_property(scope, c"allowHalfOpen")?) {
        let write =
            crate::support::shared_named_function(scope, write_after_fin, c"writeAfterFIN", 3)?;
        socket.set_property(scope, c"write", write)?;
    }
    Ok(js::value::undefined())
}

/// The `write` of a socket whose peer ended the connection, whose `this` is the socket, as
/// Node.js's `writeAfterFIN`: a write before the socket ended writes, and a later one destroys
/// the socket with an `EPIPE` error, which the callback gets in the tick queue.
fn write_after_fin(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let socket = crate::support::this_object(scope, &args)?;
    if !js::conversion::to_boolean(socket.get_property(scope, c"writableEnded")?) {
        let (chunk, encoding, callback) = (args.get(0), args.get(1), args.get(2));
        let wrote = crate::stream::writable_class::write(
            scope,
            socket,
            chunk,
            Some(encoding),
            Some(callback),
        )
        .map_err(|thrown| thrown.throw(scope))?;
        return Ok(js::value::from_bool(wrote));
    }
    let callback = if js::function::is_callable(args.get(1)) {
        args.get(1)
    } else {
        args.get(2)
    };
    let error = NodeError::new(
        ErrorKind::Error,
        "EPIPE",
        "This socket has been ended by the other party",
    )
    .to_value(scope)?;
    crate::support::next_tick_call(scope, callback, &[error])?;
    Function::call_by_name(scope, socket.handle(), c"destroy", &[error])?;
    Ok(js::value::from_bool(false))
}

/// The options of a connect, as Node.js's `lookupAndConnect` validates them before the lookup.
struct ConnectOptions {
    host: String,
    port: u16,
    local_ip: Option<IpAddr>,
    local_port: u16,
    /// The time after which a connect gives up on an address if there are more, unless
    /// `autoSelectFamily` is `false`.
    attempt_timeout: Option<Duration>,
}

/// The options `connect`'s `options` give, validated in the order of Node.js's
/// `lookupAndConnect`: `host`, `localAddress`, `localPort`, `port`, `autoSelectFamily` and
/// `autoSelectFamilyAttemptTimeout`.
fn connect_options(scope: &Scope<'_>, options: Object<'_>) -> Result<ConnectOptions, Thrown> {
    let given = options.get_property(scope, c"host")?;
    let host = if js::conversion::to_boolean(given) {
        let host = crate::errors::validate_string(scope, given, "options.host")?;
        if host.contains('\0') {
            return Err(NodeError::invalid_arg_value(
                scope,
                "options.host",
                given,
                "must be a string without null bytes",
            )
            .into());
        }
        host
    } else {
        "localhost".to_string()
    };
    let local_address = options.get_property(scope, c"localAddress")?;
    let local_ip = if js::conversion::to_boolean(local_address) {
        let ip = crate::support::rust_string(scope, local_address)
            .and_then(|address| address.parse::<IpAddr>().ok());
        match ip {
            Some(ip) => Some(ip),
            None => return Err(invalid_ip(scope, local_address)?.into()),
        }
    } else {
        None
    };
    let local_port = options.get_property(scope, c"localPort")?;
    let local_port = if js::conversion::to_boolean(local_port) {
        crate::errors::validate_number(scope, local_port, "options.localPort", f64::NEG_INFINITY)?
            as u16
    } else {
        0
    };
    let port = options.get_property(scope, c"port")?;
    let port = if port.is_undefined() {
        0
    } else {
        if !port.is_number() && !port.is_string() {
            return Err(NodeError::invalid_arg_type(
                scope,
                "options.port",
                "one of type number or string",
                port,
            )
            .into());
        }
        super::validate_port(scope, port, "Port")?
    };
    let auto_select = options.get_property(scope, c"autoSelectFamily")?;
    let auto_select = if auto_select.is_null_or_undefined() {
        super::auto_select().0
    } else {
        crate::errors::validate_boolean(scope, auto_select, "options.autoSelectFamily")?
    };
    let timeout = options.get_property(scope, c"autoSelectFamilyAttemptTimeout")?;
    let timeout = if timeout.is_null_or_undefined() {
        super::auto_select().1
    } else {
        crate::errors::validate_integer(
            scope,
            timeout,
            "options.autoSelectFamilyAttemptTimeout",
            1.0,
            2147483647.0,
        )?
        .max(10.0)
    };
    Ok(ConnectOptions {
        host,
        port,
        local_ip,
        local_port,
        attempt_timeout: auto_select.then(|| Duration::from_millis(timeout as u64)),
    })
}

/// The address family 4 or 6 that the `family` option `family` names as a number or as `IPv4` or
/// `IPv6`, or 0.
fn family_number(scope: &Scope<'_>, family: HandleValue<'_>) -> Result<u8, ExnThrown> {
    if family.is_number() {
        return Ok(match family.to_number() {
            4.0 => 4,
            6.0 => 6,
            _ => 0,
        });
    }
    Ok(if crate::support::is_str(scope, family, c"IPv4")? {
        4
    } else if crate::support::is_str(scope, family, c"IPv6")? {
        6
    } else {
        0
    })
}

/// The lookup options of a connect to a host that isn't an IP address with `dns.lookup`: the
/// options' `family`, and their `hints`, or 0 if they are falsy, as `dns.lookup` validates them.
fn default_lookup_options(
    scope: &Scope<'_>,
    options: Object<'_>,
) -> Result<crate::dns::LookupOptions, Thrown> {
    let dns_options = Object::new_plain(scope)?;
    let family = options.get_property(scope, c"family")?;
    dns_options.set_property(scope, c"family", family)?;
    let hints = options.get_property(scope, c"hints")?;
    if js::conversion::to_boolean(hints) {
        dns_options.set_property(scope, c"hints", hints)?;
    }
    let dns_options = dns_options.to_jsval_throwing(scope)?;
    crate::dns::lookup_options(scope, Some(dns_options), true)
}

/// The state of the `this` of an accessor, if it is a socket.
fn this_state<'s>(
    scope: &'s Scope<'_>,
    args: &CallbackArgs<'_>,
) -> Result<Option<(Object<'s>, SocketState<'s>)>, ExnThrown> {
    let Ok(socket) = Object::from_raw_value(scope, args.this()) else {
        return Ok(None);
    };
    Ok(socket_class::try_state_of(scope, socket)?.map(|state| (socket, state)))
}

fn get_handle(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let handle = match this_state(scope, &args)? {
        Some((_, state)) => state.data().handle.get(scope),
        None => None,
    };
    Ok(handle.map_or(js::value::null(), |handle| handle.as_value()))
}

/// The getter of `_connecting`, Node.js's alias of `this.connecting`.
fn get_connecting(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let this = crate::support::this_object(scope, &args)?;
    Ok(this.get_property(scope, c"connecting")?.get())
}

fn set_handle(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    if let Some((_, state)) = this_state(scope, &args)? {
        let handle = Object::from_value(scope, args.get(0)).ok();
        state.data_mut().handle = handle.map(Heap::from);
    }
    Ok(js::value::undefined())
}

fn get_bytes_read(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let bytes = match this_state(scope, &args)? {
        Some((_, state)) => state.data().bytes_read,
        None => 0.0,
    };
    Ok(js::value::from_f64(bytes))
}

/// The getter of `_bytesDispatched`: the bytes handed to the connection, or waiting for the
/// socket to connect.
fn get_bytes_dispatched(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let bytes = match this_state(scope, &args)? {
        Some((_, state)) => state.data().bytes_dispatched,
        None => 0.0,
    };
    Ok(js::value::from_f64(bytes))
}

/// The getter of `bytesWritten`: the bytes handed to the connection, or waiting for the socket to
/// connect, and the bytes the stream buffers, as Node.js counts them.
fn get_bytes_written(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let Some((socket, state)) = this_state(scope, &args)? else {
        return Ok(js::value::undefined());
    };
    let mut bytes = state.data().bytes_dispatched;
    if let Some(side) = WritableSide::try_of(scope, socket)? {
        let buffered: Vec<(HandleValue<'_>, HandleValue<'_>)> = side
            .get()
            .buffered
            .iter()
            .map(|write| {
                bytes += write.bytes.as_ref().map_or(0, Vec::len) as f64;
                (write.chunk.get(scope), write.encoding.get(scope))
            })
            .filter(|(chunk, _)| !chunk.is_undefined())
            .collect();
        for (chunk, encoding) in buffered {
            bytes += crate::buffer::buffer::byte_length(scope, chunk, Some(encoding))
                .map_err(|thrown| thrown.throw(scope))?;
        }
    }
    Ok(js::value::from_f64(bytes))
}

/// The getter of `pending`: whether the socket has no connection, or is connecting.
fn get_pending(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let pending = match this_state(scope, &args)? {
        Some((_, state)) => !matches!(
            state.data().link,
            Link::Tcp(_) | Link::Pipe(_) | Link::Stdin(_)
        ),
        None => true,
    };
    Ok(js::value::from_bool(pending))
}

fn get_ready_state(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let state = match this_state(scope, &args)? {
        Some((_, state)) => {
            let data = state.data();
            if matches!(data.link, Link::Connecting(_)) {
                "opening"
            } else {
                let readable = data
                    .parent
                    .readable
                    .as_ref()
                    .is_some_and(|part| part.is_readable());
                let writable = data
                    .parent
                    .writable
                    .as_ref()
                    .is_some_and(|part| part.is_writable());
                match (readable, writable) {
                    (true, true) => "open",
                    (true, false) => "readOnly",
                    (false, true) => "writeOnly",
                    (false, false) => "closed",
                }
            }
        }
        None => "closed",
    };
    js::JSString::from_str(scope, state)?.to_jsval_raw_throwing(scope)
}

/// The names of the address getters, in the order of their payloads.
const ADDRESS_GETTERS: [(&std::ffi::CStr, bool); 6] = [
    (c"remoteAddress", true),
    (c"remoteFamily", true),
    (c"remotePort", true),
    (c"localAddress", false),
    (c"localFamily", false),
    (c"localPort", false),
];

/// The getter of the address property whose index in [`ADDRESS_GETTERS`] is the payload. Reading
/// a remote address while connected defines `_peername`, after which the remote address stays
/// readable once the socket closed, as in Node.js.
fn get_address(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let Some((socket, state)) = this_state(scope, &args)? else {
        return Ok(js::value::undefined());
    };
    let index = payload.to_number() as usize;
    let (_, remote) = ADDRESS_GETTERS[index];
    let (addr, define_peername) = {
        let data = state.data();
        let connected = matches!(data.link, Link::Tcp(_));
        if remote {
            let known = connected || data.peername_defined;
            (
                data.peer.filter(|_| known),
                connected && !data.peername_defined,
            )
        } else {
            (data.local.filter(|_| connected), false)
        }
    };
    let Some(addr) = addr else {
        return Ok(js::value::undefined());
    };
    if define_peername {
        state.data_mut().peername_defined = true;
        let peername = address_object(scope, addr)?;
        socket.define_property(
            scope,
            c"_peername",
            peername,
            js::class_spec::JSPROP_ENUMERATE as u32,
        )?;
    }
    Ok(match index % 3 {
        0 => js::JSString::from_str(scope, &addr.ip().to_string())?.to_jsval_raw_throwing(scope)?,
        1 => js::JSString::from_str(scope, family(&addr))?.to_jsval_raw_throwing(scope)?,
        _ => js::value::from_f64(f64::from(addr.port())),
    })
}

#[core_runtime::jsfunction_class(
    name = "Socket",
    extends = "crate::stream::duplex_class",
    state = "SocketState",
    invalid_this = "crate::errors::invalid_this",
    self_construct
)]
pub mod socket_class {
    use super::*;

    /// <https://nodejs.org/api/net.html#new-netsocketoptions>: the stream options `options`
    /// apply, except the object modes, which throw, and `decodeStrings`, which is `false`.
    /// `signal` destroys the socket when aborted, and `connect` skips the addresses that
    /// `blockList` blocks. The callback of `onread` gets the bytes received, in its buffer, in
    /// place of `data` listeners. `fd` and `handle` are not supported.
    #[constructor(length = 1)]
    pub fn init(
        scope: &Scope<'_>,
        this: Object<'_>,
        options: Option<HandleValue<'_>>,
    ) -> Result<(), Thrown> {
        let options = options.and_then(|options| Object::from_raw_value(scope, *options).ok());
        if let Some(options) = options {
            let mut unsupported = None;
            for name in [c"objectMode", c"readableObjectMode", c"writableObjectMode"] {
                let value = options.get_property(scope, name)?;
                if js::conversion::to_boolean(value) {
                    unsupported = Some((name, value));
                    break;
                }
            }
            if let Some((name, value)) = unsupported {
                let name = format!("options.{}", name.to_string_lossy());
                return Err(
                    NodeError::invalid_arg_value(scope, &name, value, "is not supported").into(),
                );
            }
        }
        this.set_property(scope, c"connecting", false)?;
        this.set_property(scope, c"_hadError", false)?;
        this.set_property(scope, c"_parent", HandleValue::null())?;
        this.set_property(scope, c"_host", HandleValue::null())?;
        this.set_property(scope, c"_closeAfterHandlingError", false)?;
        let base = Object::new_plain(scope)?;
        if let Some(options) = options {
            base.assign(scope, options)?;
        }
        let allow_half_open =
            js::conversion::to_boolean(base.get_property(scope, c"allowHalfOpen")?);
        base.set_property(scope, c"allowHalfOpen", allow_half_open)?;
        base.set_property(scope, c"emitClose", false)?;
        base.set_property(scope, c"autoDestroy", true)?;
        base.set_property(scope, c"decodeStrings", false)?;
        crate::stream::init_duplex(scope, this, Some(base.to_jsval_throwing(scope)?))?;
        let on_end = crate::support::shared_named_function(
            scope,
            on_readable_stream_end,
            c"onReadableStreamEnd",
            0,
        )?;
        crate::events::listen(scope, this, c"on", c"end", on_end)?;
        store_onread(scope, &state_of(scope, this)?, base)?;
        this.set_property(scope, c"_sockname", HandleValue::null())?;
        this.set_property(scope, c"_pendingData", HandleValue::null())?;
        this.set_property(scope, c"_pendingEncoding", "")?;
        this.set_property(scope, c"server", HandleValue::null())?;
        this.set_property(scope, c"_server", HandleValue::null())?;
        let block_list = base.get_property(scope, c"blockList")?;
        if js::conversion::to_boolean(block_list) {
            super::super::blocklist::validate_block_list(scope, block_list, "options.blockList")?;
            this.set_property(scope, c"blockList", block_list)?;
        }
        Ok(())
    }

    /// <https://nodejs.org/api/net.html#socketconnect>: connect to `port` on `host`, which
    /// defaults to `localhost`, from `(port[, host][, listener])`, `(options[, listener])`, or an
    /// array of `[options, listener]` that `net._normalizeArgs` returned.
    /// The options `family` and `hints` select the addresses of a host that isn't an IP address
    /// as `dns.lookup` does, `lookup` replaces the lookup of the host, and `localAddress` and
    /// `localPort` set the local address and port. IPC paths are not
    /// supported. A socket without a connection, including a destroyed one, is reset with
    /// `_undestroy()` before it connects.
    pub fn connect<'s>(
        scope: &Scope<'_>,
        this: Object<'s>,
        args: RestArgs<HandleValue<'_>>,
    ) -> Result<Object<'s>, Thrown> {
        let normalized = match args.first() {
            Some(first) => super::super::normalized_args(scope, *first)?,
            None => None,
        };
        let args: Vec<HandleValue<'_>> = match normalized {
            Some((options, listener)) => vec![options, listener],
            None => args.iter().map(|arg| scope.root_value(arg.get())).collect(),
        };
        publish(scope, Topic::NetClientSocket, |message| {
            message.set_property(scope, c"socket", this)
        })?;
        let state = state_of(scope, this)?;
        let first = args.first().copied();
        let options = match first {
            Some(first) if first.is_object() && !js::function::is_callable(first) => {
                Object::from_raw_value(scope, *first).map_err(|e| Thrown::from(e.throw(scope)))?
            }
            Some(first) if super::super::is_pipe_name(scope, first)? => {
                return Err(NodeError::not_implemented("connect() to an IPC path").into());
            }
            Some(first) => {
                let options = Object::new_plain(scope)?;
                options.set_property(scope, c"port", first)?;
                if let Some(host) = args.get(1).filter(|host| host.is_string()) {
                    options.set_property(scope, c"host", *host)?;
                }
                options
            }
            None => Object::new_plain(scope)?,
        };
        if let Some(listener) = args
            .last()
            .copied()
            .filter(|last| js::function::is_callable(*last))
        {
            Function::call_by_name(
                scope,
                this.handle(),
                c"once",
                &[js::class::get_or_init_atom(scope, c"connect")?, listener],
            )?;
        }
        let path = options.get_property(scope, c"path")?;
        if options.get_property(scope, c"port")?.is_undefined()
            && (path.is_null() || path.is_undefined())
        {
            return Err(NodeError::new(
                ErrorKind::TypeError,
                "ERR_MISSING_ARGS",
                "The \"options\" or \"port\" or \"path\" argument must be specified",
            )
            .into());
        }
        // A socket whose peer ended the connection has `writeAfterFIN` as its own `write`.
        let write = this.get_property(scope, c"write")?;
        let proto_write = prototype_object(scope)?.get_property(scope, c"write")?;
        if !js::comparison::strictly_equal(scope, write, proto_write)? {
            this.set_property(scope, c"write", proto_write)?;
        }
        let destroyed = state.destroyed(scope);
        let unlinked = matches!(state.data().link, Link::None);
        if destroyed && std::mem::take(&mut state.data_mut().peername_defined) {
            this.set_property(scope, c"_peername", HandleValue::null())?;
        }
        if unlinked {
            crate::stream::readable_class::undestroy(scope, this)?;
            this.set_property(scope, c"_sockname", HandleValue::null())?;
            let next_buffer = {
                let mut data = state.data_mut();
                data.bytes_read = 0.0;
                data.bytes_dispatched = 0.0;
                data.onread.as_mut().and_then(|onread| {
                    onread.reading = false;
                    onread.waiting.clear();
                    onread.next_buffer.get(scope)
                })
            };
            if let Some(next_buffer) = next_buffer {
                super::fill_onread_buffer(scope, &state, next_buffer)?;
            }
        }
        if js::conversion::to_boolean(path) {
            return Err(NodeError::not_implemented("connect() to an IPC path").into());
        }
        let ConnectOptions {
            host,
            port,
            local_ip,
            local_port,
            attempt_timeout,
        } = super::connect_options(scope, options)?;
        this.set_property(scope, c"_host", host.as_str())?;
        let rules = crate::net::blocklist::rules_of(scope, this.get_property(scope, c"blockList")?);
        let in_use = {
            let data = state.data();
            match data.link {
                Link::Tcp(_) => Some(("EISCONN", data.local)),
                // A connect that waits for a `lookup` callback is replaced.
                Link::Connecting(_) if data.lookup.as_ref().is_none_or(|lookup| lookup.in_use) => {
                    Some(("EALREADY", None))
                }
                _ => None,
            }
        };
        if host.parse::<IpAddr>().is_ok() {
            if let Some((code, local)) = in_use {
                return Ok(super::connect_in_use(
                    scope, this, code, &host, port, local,
                )?);
            }
            let target = ConnectTarget {
                port,
                family: 0,
                hints: 0,
                rules,
                local_ip,
                local_port,
                attempt_timeout: None,
            };
            super::connect(scope, this, &state, host, None, target)?;
            return Ok(this);
        }
        let lookup = options.get_property(scope, c"lookup")?;
        if !lookup.is_null_or_undefined() {
            validate_function(scope, lookup, "options.lookup")?;
        }
        let (family, hints) = if lookup.is_null_or_undefined() {
            let parsed = super::default_lookup_options(scope, options)?;
            (parsed.family, parsed.hints)
        } else {
            let family = options.get_property(scope, c"family")?;
            (super::family_number(scope, family)?, 0)
        };
        let attempt_timeout =
            attempt_timeout.filter(|_| !matches!(family, 4 | 6) && local_ip.is_none());
        let target = ConnectTarget {
            port,
            family,
            hints,
            rules,
            local_ip,
            local_port,
            attempt_timeout,
        };
        if !lookup.is_null_or_undefined() {
            let pending = PendingLookup {
                id: state.data_mut().next_id(),
                host: host.clone(),
                target,
                all: attempt_timeout.is_some(),
                in_use: in_use.is_some(),
            };
            super::connect_after_lookup(scope, this, &state, lookup, options, pending)?;
            return Ok(this);
        }
        let in_use = matches!(state.data().link, Link::Tcp(_) | Link::Connecting(_));
        if in_use {
            super::lookup_in_use(scope, this, &state, host, target)?;
            return Ok(this);
        }
        super::connect(scope, this, &state, host, None, target)?;
        Ok(this)
    }

    #[method(name = "_read", length = 1)]
    pub fn read_impl(scope: &Scope<'_>, this: Object<'_>) -> Result<(), ExnThrown> {
        let state = state_of(scope, this)?;
        resume_onread(scope, this, &state)?;
        let (connected, waiting) = {
            let data = state.data();
            let connected = matches!(data.link, Link::Tcp(_) | Link::Pipe(_));
            let onread = data.onread.as_ref();
            (
                connected,
                onread.is_some_and(|onread| !onread.waiting.is_empty()),
            )
        };
        if !connected {
            state.data_mut().read_pending = true;
        } else if !waiting {
            start_read(scope, this, &state)?;
        }
        Ok(())
    }

    /// <https://nodejs.org/api/net.html#socketpause>: also stops the reads for the `onread`
    /// option.
    pub fn pause<'s>(scope: &Scope<'_>, this: Object<'s>) -> Result<Object<'s>, ExnThrown> {
        if let Some(state) = try_state_of(scope, this)? {
            if let Some(onread) = &mut state.data_mut().onread {
                onread.reading = false;
            }
        }
        crate::stream::readable_class::pause(scope, this)
    }

    /// <https://nodejs.org/api/net.html#socketresume>: also resumes the reads for the `onread`
    /// option.
    pub fn resume<'s>(scope: &Scope<'_>, this: Object<'s>) -> Result<Object<'s>, ExnThrown> {
        // The tick that the stream queues calls `read`, which resumes the reads too. It runs before
        // the tick that `resume_onread` queues, so that it can't resume the reads after the
        // `onread` callback stopped them again.
        let this = crate::stream::readable_class::resume(scope, this)?;
        if let Some(state) = try_state_of(scope, this)? {
            resume_onread(scope, this, &state)?;
        }
        Ok(this)
    }

    /// `socket.read(size)`: also resumes the reads for the `onread` option.
    #[method(length = 1)]
    pub fn read<'s>(
        scope: &'s Scope<'_>,
        this: Object<'_>,
        size: Option<HandleValue<'_>>,
    ) -> Result<HandleValue<'s>, ExnThrown> {
        if let Some(state) = try_state_of(scope, this)? {
            resume_onread(scope, this, &state)?;
        }
        crate::stream::readable_class::read(scope, this, size)
    }

    /// Write `chunk`, a `Buffer`, or a string in `encoding`.
    #[method(name = "_write")]
    pub fn write_impl(
        scope: &Scope<'_>,
        this: Object<'_>,
        chunk: HandleValue<'_>,
        encoding: HandleValue<'_>,
        callback: HandleValue<'_>,
    ) -> Result<(), Thrown> {
        let chunk = match js::ArrayBufferView::from_value(scope, chunk) {
            Some(view) => Chunk::View(view),
            None => Chunk::Bytes(
                chunk_bytes(scope, chunk, Some(encoding))?
                    .unwrap_or_default()
                    .0,
            ),
        };
        Ok(write_chunk(scope, this, chunk, callback)?)
    }

    /// Write the buffered writes `chunks`, an array of `{ chunk, encoding }` entries, together.
    #[method(name = "_writev")]
    pub fn writev_impl(
        scope: &Scope<'_>,
        this: Object<'_>,
        chunks: HandleValue<'_>,
        callback: HandleValue<'_>,
    ) -> Result<(), Thrown> {
        let mut bytes = Vec::new();
        if let Ok(chunks) = Object::from_raw_value(scope, *chunks) {
            if let Ok(array) = chunks.cast::<js::Array>() {
                for entry in array.to_vec(scope)? {
                    let Ok(entry) = Object::from_value(scope, entry) else {
                        continue;
                    };
                    let chunk = entry.get_property(scope, c"chunk")?;
                    let encoding = entry.get_property(scope, c"encoding")?;
                    append_chunk(scope, &mut bytes, chunk, encoding)?;
                }
            }
        }
        Ok(write_chunk(scope, this, Chunk::Bytes(bytes), callback)?)
    }

    #[method(name = "_final")]
    pub fn final_impl(
        scope: &Scope<'_>,
        this: Object<'_>,
        callback: HandleValue<'_>,
    ) -> Result<(), ExnThrown> {
        let state = state_of(scope, this)?;
        if defer_until_connected(&state, None, callback).is_ok() {
            return start_securing(scope, this, &state);
        }
        if !matches!(state.data().link, Link::Tcp(_) | Link::Pipe(_)) {
            Function::call(
                scope,
                HandleValue::undefined(),
                callback,
                js::function::EmptyArgs,
            )?;
            return Ok(());
        }
        write_or_shutdown(scope, this, &state, None, callback)
    }

    /// Cancel the connect, read and write in progress, drop the connection, call `callback`
    /// with `error`, and then emit `close` with whether `error` is given in a later event loop
    /// turn. A socket that never connected emits `close` without an argument in the tick queue.
    /// The server that accepted the socket counts one connection less. A shutdown waiting for
    /// the connect gets `ERR_SOCKET_CLOSED_BEFORE_CONNECTION`, and a write waiting for it gets
    /// the error from the `close` listener that the write added.
    #[method(name = "_destroy")]
    pub fn destroy_impl(
        scope: &Scope<'_>,
        this: Object<'_>,
        error: HandleValue<'_>,
        callback: HandleValue<'_>,
    ) -> Result<(), ExnThrown> {
        let state = state_of(scope, this)?;
        clear_timer(&state);
        let (connected, deferred, server) = {
            let mut data = state.data_mut();
            let connected = !matches!(data.link, Link::None);
            (
                connected,
                data.take_deferred(scope),
                data.server.take_rooted(scope),
            )
        };
        write_held(scope, &state)?;
        release(scope, this, state)?;
        if let Some((_, deferred, None)) = deferred {
            closed_before_connection(scope, deferred)?;
        }
        Function::call(scope, HandleValue::undefined(), callback, &[error])?;
        if connected {
            // The connection closes after a millisecond, as `setTimeout` without a delay runs a
            // callback, so `close` follows the `error` event's handlers, the reactions they
            // start, and the I/O already completed.
            let close = crate::support::shared_function(scope, emit_close, 0)?;
            let had_error =
                scope.root_value(js::value::from_bool(js::conversion::to_boolean(error)));
            let callable =
                js::Callable::from_jsval_throwing(scope, close.to_jsval_throwing(scope)?, ())?;
            core_runtime::event_loop::timer::start_timer(
                scope,
                callable,
                this.to_jsval_throwing(scope)?,
                &[had_error],
                Duration::from_millis(1),
                false,
                None,
            )
            .ok_or_else(|| {
                core_runtime::event_loop::throw_no_event_loop(scope, "socket.destroy")
            })?;
        } else {
            crate::support::emit_later(scope, this, c"close", &[])?;
        }
        if let Some(server) = server {
            super::super::server::connection_closed(scope, server)?;
        }
        Ok(())
    }

    /// <https://nodejs.org/api/net.html#socketsettimeouttimeout-callback>: emit `timeout` once
    /// the socket is idle for `timeout` milliseconds, or never for 0.
    #[method(length = 2)]
    pub fn set_timeout<'s>(
        scope: &Scope<'_>,
        this: Object<'s>,
        timeout: HandleValue<'_>,
        callback: Option<HandleValue<'_>>,
    ) -> Result<Object<'s>, Thrown> {
        let state = state_of(scope, this)?;
        if state.destroyed(scope) {
            return Ok(this);
        }
        let msecs = crate::timers::get_timer_duration(scope, timeout, "msecs")?;
        let callback = callback.filter(|callback| !callback.is_undefined());
        if let Some(callback) = callback {
            validate_function(scope, callback, "callback")?;
        }
        let delay = if msecs > 0.0 { msecs.max(1.0) } else { 0.0 };
        let now = now_ms();
        // A pending timer that fires before the new timeout ends stays, and waits for the rest
        // of the timeout once it fires. A timeout of 0 lets it fire without effect.
        let rearm = {
            let mut data = state.data_mut();
            data.timeout = delay;
            data.active_at = now;
            let pending = data.timer.is_some_and(on_active_loop);
            delay > 0.0 && (!pending || data.timer_due > now + delay)
        };
        this.set_property(scope, c"timeout", msecs)?;
        if rearm {
            clear_timer(&state);
            arm_timer(scope, this, &state, delay)?;
        }
        if let Some(callback) = callback {
            let method = if msecs > 0.0 {
                c"once"
            } else {
                c"removeListener"
            };
            let callback = Object::from_raw_value(scope, *callback)?;
            crate::events::listen(scope, this, method, c"timeout", callback)?;
        }
        Ok(this)
    }

    /// <https://nodejs.org/api/net.html#socketaddress>: the local address, port and family, or
    /// an empty object without a connection.
    pub fn address<'s>(scope: &'s Scope<'_>, this: Object<'_>) -> Result<Object<'s>, ExnThrown> {
        let local = {
            let state = state_of(scope, this)?;
            let data = state.data();
            data.local.filter(|_| matches!(data.link, Link::Tcp(_)))
        };
        match local {
            Some(addr) => address_object(scope, addr),
            None => Object::new_plain(scope),
        }
    }

    /// <https://nodejs.org/api/net.html#socketsetnodelaynodelay>: has no effect.
    #[method(length = 1)]
    pub fn set_no_delay<'s>(this: Object<'s>) -> Result<Object<'s>, ExnThrown> {
        Ok(this)
    }

    /// <https://nodejs.org/api/net.html#socketsetkeepaliveenable-initialdelay>: has no effect.
    #[method(length = 4)]
    pub fn set_keep_alive<'s>(this: Object<'s>) -> Result<Object<'s>, ExnThrown> {
        Ok(this)
    }

    /// <https://nodejs.org/api/net.html#socketref>: the socket's connect, reads and writes keep
    /// the event loop alive again.
    #[method(name = "ref")]
    pub fn ref_impl<'s>(scope: &Scope<'_>, this: Object<'s>) -> Result<Object<'s>, ExnThrown> {
        set_referenced(&state_of(scope, this)?, true);
        Ok(this)
    }

    /// <https://nodejs.org/api/net.html#socketunref>: the socket's connect, reads and writes
    /// don't keep the event loop alive. Its idle timer only does for a referenced socket of the
    /// host's HTTP client.
    pub fn unref<'s>(scope: &Scope<'_>, this: Object<'s>) -> Result<Object<'s>, ExnThrown> {
        set_referenced(&state_of(scope, this)?, false);
        Ok(this)
    }

    /// Destroy the socket once it wrote what it buffers, ending it first, as Node.js's
    /// `destroySoon` does.
    pub fn destroy_soon(scope: &Scope<'_>, this: Object<'_>) -> Result<(), ExnThrown> {
        let state = state_of(scope, this)?;
        let writable = state
            .data()
            .parent
            .writable
            .as_ref()
            .is_some_and(|part| part.is_writable());
        if writable {
            Function::call_by_name(scope, this.handle(), c"end", js::function::EmptyArgs)?;
        }
        let finished = state
            .data()
            .parent
            .writable
            .as_ref()
            .is_some_and(|part| part.flags.contains(W::FINISHED));
        if finished {
            Function::call_by_name(scope, this.handle(), c"destroy", js::function::EmptyArgs)?;
        } else {
            let destroy = this.get_property(scope, c"destroy")?;
            Function::call_by_name(
                scope,
                this.handle(),
                c"once",
                &[js::class::get_or_init_atom(scope, c"finish")?, destroy],
            )?;
        }
        Ok(())
    }

    /// <https://nodejs.org/api/net.html#socketresetanddestroy>: a socket without a connection
    /// is destroyed with `ERR_SOCKET_CLOSED`, and a pipe or standard input throws
    /// `ERR_INVALID_HANDLE_TYPE`. A TCP connection is reset with `_reset`, and a connect in
    /// progress once it connected. On wasm, the connection is closed without a reset.
    pub fn reset_and_destroy<'s>(
        scope: &Scope<'_>,
        this: Object<'s>,
    ) -> Result<Object<'s>, ExnThrown> {
        let state = state_of(scope, this)?;
        let (unconnected, connecting, other_handle) = {
            let data = state.data();
            (
                matches!(data.link, Link::None),
                matches!(data.link, Link::Connecting(_)),
                matches!(data.link, Link::Pipe(_) | Link::Stdin(_)),
            )
        };
        if other_handle {
            return Err(NodeError::new(
                ErrorKind::TypeError,
                "ERR_INVALID_HANDLE_TYPE",
                "This handle type cannot be sent",
            )
            .throw(scope));
        }
        if unconnected {
            let error = NodeError::new(ErrorKind::Error, "ERR_SOCKET_CLOSED", "Socket is closed")
                .to_value(scope)?;
            Function::call_by_name(scope, this.handle(), c"destroy", &[error])?;
        } else if connecting {
            let reset = crate::support::shared_function(scope, reset_on_connect, 0)?;
            crate::events::listen(scope, this, c"once", c"connect", reset)?;
        } else {
            Function::call_by_name(scope, this.handle(), c"_reset", js::function::EmptyArgs)?;
        }
        Ok(this)
    }

    /// Destroy the socket, resetting its connection, as Node.js's `_reset` does.
    #[method(name = "_reset")]
    pub fn reset<'s>(scope: &'s Scope<'_>, this: Object<'s>) -> Result<HandleValue<'s>, ExnThrown> {
        state_of(scope, this)?.data_mut().reset = true;
        Function::call_by_name(scope, this.handle(), c"destroy", js::function::EmptyArgs)
    }

    /// Define `_handle`, `readyState`, `pending`, the byte counts, the address getters and
    /// `_connecting`.
    #[setup]
    pub fn setup(scope: &Scope<'_>, _ctor: Object<'_>, proto: Object<'_>) -> Result<(), ExnThrown> {
        let enumerable = js::class_spec::JSPROP_ENUMERATE as u32;
        let getter = Function::new_callback(scope, c"_handle", 0, get_handle, ())?;
        let setter = Function::new_callback(scope, c"_handle", 1, set_handle, ())?;
        proto.define_accessor(scope, c"_handle", Some(*getter), Some(*setter), 0)?;
        for (name, body, flags) in [
            (c"readyState", get_ready_state as js::function::Callback, 0),
            (c"pending", get_pending, 0),
            (c"bytesRead", get_bytes_read, enumerable),
            (c"_bytesDispatched", get_bytes_dispatched, enumerable),
            (c"bytesWritten", get_bytes_written, enumerable),
        ] {
            let getter = Function::new_callback(scope, name, 0, body, ())?;
            proto.define_accessor(scope, name, Some(*getter), None, flags)?;
        }
        for (index, (name, _)) in ADDRESS_GETTERS.iter().enumerate() {
            let getter = Function::new_callback(scope, name, 0, get_address, index as f64)?;
            proto.define_accessor(scope, name, Some(*getter), None, enumerable)?;
        }
        let getter = Function::new_callback(scope, c"_connecting", 0, get_connecting, ())?;
        let permanent = js::class_spec::JSPROP_PERMANENT as u32;
        proto.define_accessor(scope, c"_connecting", Some(*getter), None, permanent)?;
        Ok(())
    }
}
