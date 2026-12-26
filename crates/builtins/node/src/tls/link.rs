// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The halves of a TLS connection, over the halves of the connection below it, and the
//! halves of a connection over a JavaScript stream.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use std::task::{Poll, Waker};

use futures_channel::oneshot;
use js::conversion::ToJSVal;
use js::error::ExnThrown;
use js::function::CallbackArgs;
use js::gc::handle::RootedHeap;
use js::gc::scope::Scope;
use js::native::Value;
use js::prelude::HandleValue;
use js::{Function, Object};
use platform::net::{NetError, Received};
use platform::tls::{Session, TlsError};

use crate::http::host_client::Incoming;
use crate::net::socket::{LinkReader, LinkWriter, ReadError};

/// The session that both halves of a TLS connection use.
pub(crate) type SharedSession = Rc<RefCell<Session>>;

/// The reading half of a TLS connection.
pub(crate) struct TlsReader {
    inner: LinkReader,
    session: SharedSession,
    /// Application data that was received with the end of the handshake.
    early: Vec<u8>,
    /// How the session ended, once the data before that was returned.
    ended: Option<Result<(), TlsError>>,
}

impl TlsReader {
    /// `early` is the application data already received, and `closed` whether the peer closed the
    /// session after it.
    pub(super) fn new(
        inner: LinkReader,
        session: SharedSession,
        early: Vec<u8>,
        closed: bool,
    ) -> Self {
        TlsReader {
            inner,
            session,
            early,
            ended: closed.then_some(Ok(())),
        }
    }

    /// Make closing the connection reset it.
    pub(crate) fn reset_on_close(&self) {
        self.inner.reset_on_close();
    }

    /// The next application data, or how the connection ended. Data is empty if the peer only sent
    /// messages of the protocol, which can have changed what the session holds, such as the
    /// sessions to resume.
    pub(crate) async fn receive(&mut self) -> Result<Incoming, ReadError> {
        if !self.early.is_empty() {
            let early = std::mem::take(&mut self.early);
            return Ok(Incoming::Bytes(Received::Bytes(early)));
        }
        match self.ended.take() {
            Some(Ok(())) => return Ok(Incoming::Bytes(Received::End)),
            Some(Err(error)) => return Err(ReadError::Tls(error)),
            None => {}
        }
        // The halves of connections contain each other, so their futures do too.
        let ciphertext = match Box::pin(self.inner.receive()).await? {
            Incoming::Bytes(Received::Bytes(bytes)) => bytes,
            other => return Ok(other),
        };
        let mut plaintext = Vec::new();
        match self
            .session
            .borrow_mut()
            .receive(&ciphertext, &mut plaintext)
        {
            Ok(false) => {}
            Ok(true) => self.ended = Some(Ok(())),
            Err(error) if plaintext.is_empty() => return Err(ReadError::Tls(error)),
            Err(error) => self.ended = Some(Err(error)),
        }
        Ok(Incoming::Bytes(Received::Bytes(plaintext)))
    }
}

/// The size of the pieces in which a write is encrypted while the connection takes all of it.
const ENCRYPT_PIECE: usize = 64 * 1024;

/// The writing half of a TLS connection.
pub(crate) struct TlsWriter {
    inner: LinkWriter,
    session: SharedSession,
    /// Encrypted bytes that the connection didn't take yet.
    pending: Vec<u8>,
    /// Whether nothing is sent until [`TlsWriter::release`].
    held: bool,
}

impl TlsWriter {
    /// If `held` is set, nothing is sent until [`TlsWriter::release`]. The last message of a
    /// client's handshake waits until the server is accepted, as in Node.js.
    pub(super) fn new(inner: LinkWriter, session: SharedSession, held: bool) -> Self {
        TlsWriter {
            inner,
            session,
            pending: Vec::new(),
            held,
        }
    }

    /// Send what waits, as much as the connection takes without waiting.
    pub(crate) fn release(&mut self) {
        self.held = false;
        self.flush_now();
    }

    /// Whether encrypted bytes wait for the connection.
    pub(crate) fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// Send as much of what the session has to send as the connection takes without waiting.
    pub(crate) fn flush_now(&mut self) {
        if self.held {
            return;
        }
        self.pending
            .append(&mut self.session.borrow_mut().take_outgoing());
        if !self.pending.is_empty() {
            self.pending = self.inner.try_write(std::mem::take(&mut self.pending));
        }
    }

    /// Encrypt `data` while the connection takes the encrypted bytes without waiting, and return
    /// the data that wasn't encrypted.
    pub(crate) fn try_write(&mut self, mut data: Vec<u8>) -> Vec<u8> {
        let mut taken = 0;
        self.flush_now();
        while taken < data.len() && self.pending.is_empty() {
            let end = data.len().min(taken + ENCRYPT_PIECE);
            if self.session.borrow_mut().send(&data[taken..end]).is_err() {
                break;
            }
            taken = end;
            self.flush_now();
        }
        data.split_off(taken)
    }

    async fn flush(&mut self) -> Result<(), NetError> {
        self.pending
            .append(&mut self.session.borrow_mut().take_outgoing());
        let pending = std::mem::take(&mut self.pending);
        if pending.is_empty() {
            return Ok(());
        }
        let sent = Cell::new(0);
        Box::pin(self.inner.write(&pending, &sent)).await
    }

    /// Encrypt and send `piece`, after the bytes that already wait.
    pub(crate) async fn write(&mut self, piece: &[u8]) -> Result<(), NetError> {
        // This only fails before the session is connected, when it has no writing half yet.
        let _ = self.session.borrow_mut().send(piece);
        self.flush().await
    }

    /// End the session, and this side of the connection.
    pub(crate) async fn shutdown(&mut self) -> Result<(), NetError> {
        self.session.borrow_mut().close();
        self.flush().await?;
        Box::pin(self.inner.shutdown()).await
    }

    /// Drop this half, and make closing the connection reset it.
    pub(crate) fn close_with_reset(self) {
        self.inner.close_with_reset();
    }
}

/// How a handshake ended.
pub(super) enum Handshake {
    /// The handshake completed. The bytes are application data received with its end, and the flag
    /// is whether the peer closed the session after them.
    Done(Vec<u8>, bool),
    /// A server session waits for [`Session::accept`].
    ClientHello,
    /// The peer ended the connection.
    End,
    Failed(ReadError),
}

/// Continue the handshake of `session` over a connection, until it ends or waits for [`Session::accept`]. Before
/// it returns an error of the session, the alert for the error was sent. The session still holds
/// what it has to send once the handshake completed.
pub(super) async fn handshake(
    reader: &mut LinkReader,
    writer: &mut LinkWriter,
    session: &SharedSession,
    mut received: Vec<u8>,
) -> Handshake {
    let mut early = Vec::new();
    let mut closed = false;
    loop {
        let mut failure = None;
        if !received.is_empty() {
            match session.borrow_mut().receive(&received, &mut early) {
                Ok(ended) => closed |= ended,
                Err(error) => failure = Some(error),
            }
        }
        if failure.is_none() && !session.borrow().is_handshaking() {
            return Handshake::Done(early, closed);
        }
        let outgoing = session.borrow_mut().take_outgoing();
        if !outgoing.is_empty() {
            let sent = Cell::new(0);
            let written = writer.write(&outgoing, &sent).await;
            if let (None, Err(error)) = (&failure, written) {
                return Handshake::Failed(ReadError::Net(error));
            }
        }
        if let Some(error) = failure {
            return Handshake::Failed(ReadError::Tls(error));
        }
        if session.borrow().client_hello().is_some() {
            return Handshake::ClientHello;
        }
        if closed {
            return Handshake::End;
        }
        received = match reader.receive().await {
            Ok(Incoming::Bytes(Received::Bytes(bytes))) => bytes,
            Ok(Incoming::Bytes(Received::Stopped)) => Vec::new(),
            Ok(Incoming::Bytes(Received::End) | Incoming::Response(_)) => return Handshake::End,
            Err(error) => return Handshake::Failed(error),
        };
    }
}

/// The number of bytes read from a stream and not yet processed at which the stream is paused.
const STREAM_HIGH_WATER_MARK: usize = 64 * 1024;

/// A JavaScript stream below a TLS connection. The TLS socket's listeners on the stream
/// call [`StreamPipe::push`] with what it reads.
pub(crate) struct StreamPipe {
    stream: RootedHeap<js::object::Object>,
    /// The chunks read, and `None` for the end of the stream.
    incoming: RefCell<VecDeque<Option<Vec<u8>>>>,
    /// The number of bytes in `incoming`.
    buffered: Cell<usize>,
    /// Whether the stream was paused because of what is in `incoming`.
    paused: Cell<bool>,
    waker: RefCell<Option<Waker>>,
    /// Whether the operations of the TLS socket keep the event loop alive, which they only do while
    /// there is something to process. What the stream itself waits for keeps it alive otherwise.
    referenced: js::promise::FutureRef,
}

impl StreamPipe {
    pub(crate) fn new(stream: Object<'_>, referenced: js::promise::FutureRef) -> Rc<Self> {
        Rc::new(StreamPipe {
            stream: RootedHeap::new(stream),
            incoming: RefCell::new(VecDeque::new()),
            buffered: Cell::new(0),
            paused: Cell::new(false),
            waker: RefCell::new(None),
            referenced,
        })
    }

    pub(crate) fn stream<'s>(&self, scope: &'s Scope<'_>) -> Object<'s> {
        self.stream.get(scope)
    }

    /// The halves of the connection.
    pub(crate) fn halves(self: &Rc<Self>) -> (LinkReader, LinkWriter) {
        (
            LinkReader::Stream(StreamReader(Rc::clone(self))),
            LinkWriter::Stream(StreamWriter(Rc::clone(self))),
        )
    }

    /// Add `chunk`, or the end of the stream for `None`, to what the connection receives. Returns
    /// whether the stream is to be paused.
    pub(crate) fn push(&self, chunk: Option<Vec<u8>>) -> bool {
        let length = chunk.as_ref().map_or(0, Vec::len);
        self.buffered.set(self.buffered.get() + length);
        self.incoming.borrow_mut().push_back(chunk);
        self.referenced.set_referenced(true);
        if let Some(waker) = self.waker.borrow_mut().take() {
            waker.wake();
        }
        let pause = !self.paused.get() && self.buffered.get() >= STREAM_HIGH_WATER_MARK;
        self.paused.set(self.paused.get() || pause);
        pause
    }

    /// Run `call` on the stream in a task of the event loop. It is dropped if no event loop is
    /// active.
    fn queue(self: &Rc<Self>, call: StreamCall) {
        let task = Box::new(StreamTask {
            pipe: Rc::clone(self),
            call,
        });
        core_runtime::event_loop::with_active_event_loop(|event_loop| {
            event_loop.queue_ready(task);
        });
    }
}

/// The reading half of a connection over a stream.
pub(crate) struct StreamReader(Rc<StreamPipe>);

impl StreamReader {
    pub(crate) async fn receive(&mut self) -> Received {
        let pipe = &self.0;
        let chunk = std::future::poll_fn(|cx| match pipe.incoming.borrow_mut().pop_front() {
            Some(chunk) => Poll::Ready(chunk),
            None => {
                *pipe.waker.borrow_mut() = Some(cx.waker().clone());
                pipe.referenced.set_referenced(false);
                Poll::Pending
            }
        })
        .await;
        let Some(chunk) = chunk else {
            return Received::End;
        };
        pipe.buffered.set(pipe.buffered.get() - chunk.len());
        if pipe.buffered.get() == 0 && pipe.paused.replace(false) {
            pipe.queue(StreamCall::Resume);
        }
        Received::Bytes(chunk)
    }
}

/// The writing half of a connection over a stream.
pub(crate) struct StreamWriter(Rc<StreamPipe>);

impl StreamWriter {
    /// Write `piece` to the stream, and wait for the callback of its `write`. If the write fails,
    /// this never completes: the stream's `error` or `close` event ends the TLS socket.
    pub(crate) async fn write(&mut self, piece: &[u8]) {
        let (done, written) = oneshot::channel();
        self.0.queue(StreamCall::Write(piece.to_vec(), done));
        if written.await.is_err() {
            std::future::pending::<()>().await;
        }
    }

    /// End the stream's writable side.
    pub(crate) fn shutdown(&mut self) {
        self.0.queue(StreamCall::End);
    }
}

/// A call of a method of a stream below a TLS connection.
enum StreamCall {
    /// `write` with these bytes and a callback that completes the sender, or drops it for an error.
    Write(Vec<u8>, oneshot::Sender<()>),
    End,
    Resume,
}

struct StreamTask {
    pipe: Rc<StreamPipe>,
    call: StreamCall,
}

/// The write to a stream whose callback completes `done`.
#[core_runtime::jsclass(hidden)]
pub(crate) struct StreamWrite {
    #[no_trace]
    done: Option<oneshot::Sender<()>>,
}

#[core_runtime::jsmethods]
impl StreamWrite {}

/// The callback of a write to a stream, whose payload is its [`StreamWrite`].
fn stream_written(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let write = js::function::cast_payload::<StreamWrite>(scope, payload);
    let done = write.data_mut().done.take();
    if let Some(done) = done.filter(|_| !js::conversion::to_boolean(args.get(0))) {
        let _ = done.send(());
    }
    Ok(js::value::undefined())
}

impl core_runtime::event_loop::Task for StreamTask {
    fn kind(&self) -> &'static str {
        "TLS stream"
    }

    fn run(
        self: Box<Self>,
        scope: &Scope<'_>,
        _id: core_runtime::event_loop::TaskId,
    ) -> Result<(), ExnThrown> {
        let stream = self.pipe.stream.get(scope);
        match self.call {
            StreamCall::Write(bytes, done) => {
                let write = js::class::create_instance_with::<StreamWriteImpl>(scope, |_| {
                    StreamWriteImpl { done: Some(done) }
                })?;
                let callback = Function::new_callback(scope, c"", 1, stream_written, write)?;
                let args = [
                    crate::buffer::buffer_from_vec(scope, bytes)?.to_jsval_throwing(scope)?,
                    (*callback).to_jsval_throwing(scope)?,
                ];
                Function::call_by_name(scope, stream.handle(), c"write", &args)?;
            }
            StreamCall::End => {
                Function::call_by_name(scope, stream.handle(), c"end", js::function::EmptyArgs)?;
            }
            StreamCall::Resume => {
                Function::call_by_name(scope, stream.handle(), c"resume", js::function::EmptyArgs)?;
            }
        }
        Ok(())
    }
}
