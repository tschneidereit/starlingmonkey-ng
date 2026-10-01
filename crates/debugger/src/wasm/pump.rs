// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Connections over p3 streams. Each stream's in-flight read or write is kept in a pump, which
//! the running-mode future polls while the debuggee runs and a blocking call polls from inside
//! wit-bindgen's `block_on`. A p3 operation is registered with the task that polled it last.
//!
//! `block_on` waits in a synchronous `waitable-set.wait`. Until it returns, other requests
//! in flight on the instance and their timers stay suspended. It also runs every task spawned
//! while it runs, and doesn't return until they completed, so the futures passed to it must not
//! spawn tasks. Tasks spawned while a received message is handled are spawned onto the enclosing
//! task, which runs them once the debugger stops blocking. The connection blocks this way in
//! `recv_blocking`, which waits for the next message while the debuggee is paused or before the
//! client configured the session, in `flush`, which waits until every queued message is written,
//! and in `close`, which waits at most [`WRITE_TIMEOUT`].
//!
//! `block_on` doesn't return while an operation it polled is pending, even if its future has
//! completed. Every blocking call therefore cancels the operations it leaves in flight before its
//! future completes. A cancelled write keeps the bytes it didn't write for the next write. If no
//! bytes are accepted for [`WRITE_TIMEOUT`], the connection ends.

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::future::{poll_fn, Future};
use std::pin::{pin, Pin};
use std::task::{ready, Context, Poll, Waker};
use std::time::Duration;

use platform::clock::Instant;
use wit_bindgen::rt::async_support::StreamVtable;
use wit_bindgen::{
    block_on, AbiBuffer, StreamRead, StreamReader, StreamResult, StreamWrite, StreamWriter,
};

use crate::connection::{Connection, LocalFuture, Received, WRITE_TIMEOUT};
use dap_framing::{write_message, Framer};

use crate::sequencer::Sequencer;

/// The capacity of each read of a connection's input.
const READ_CAPACITY: usize = 16 * 1024;

/// The number of queued outgoing bytes above which `output` events are discarded (see
/// [`PumpConnection`]'s `send`).
const MAX_QUEUED_BYTES: usize = 16 * 1024 * 1024;

/// The bytes of a write, and how many of them were written.
type WriteBuffer = AbiBuffer<&'static StreamVtable<u8>>;

/// A write in flight.
struct PendingWrite {
    write: Pin<Box<StreamWrite<'static, u8>>>,
    started: Instant,
    /// Resolves once no bytes were accepted for [`WRITE_TIMEOUT`].
    timeout: LocalFuture<'static>,
}

/// The in-flight read of a p3 stream, kept in a slot that any task can poll. The task that
/// polls it owns the read's waitable at that moment. A read in flight can be cancelled with
/// [`ReadPump::cancel`], which keeps the stream.
pub(crate) struct ReadPump<T: 'static> {
    /// The read in flight. It borrows `*rx`, so it is declared first, which drops it first.
    read: Option<Pin<Box<StreamRead<'static, T>>>>,
    /// The reading end, boxed so that its address stays the same while `read` borrows it. `None`
    /// once the stream ended.
    rx: Option<Box<StreamReader<T>>>,
    /// The buffer into which the next read reads, passed back with [`ReadPump::reuse`].
    spare: Vec<T>,
    /// The capacity of each read.
    capacity: usize,
    eof: bool,
    /// The waker of the running-mode future's last poll.
    pub(crate) driver: Option<Waker>,
}

impl<T: 'static> ReadPump<T> {
    pub(crate) fn new(rx: StreamReader<T>, capacity: usize) -> Self {
        Self {
            read: None,
            rx: Some(Box::new(rx)),
            spare: Vec::new(),
            capacity,
            eof: false,
            driver: None,
        }
    }

    /// Whether the writing end was dropped and every value was read, or [`ReadPump::end`] was
    /// called.
    pub(crate) fn eof(&self) -> bool {
        self.eof
    }

    /// Drop the reading end and any read in flight. The pump then reports the stream ended.
    pub(crate) fn end(&mut self) {
        self.read = None;
        self.rx = None;
        self.eof = true;
    }

    /// Poll the in-flight read with `cx`, starting one if none is in flight. Returns the values
    /// read, which may be empty, or `None` once the stream ended. Passing the returned buffer to
    /// [`ReadPump::reuse`] lets the next read use it.
    pub(crate) fn poll_read(&mut self, cx: &mut Context<'_>) -> Poll<Option<Vec<T>>> {
        if self.eof {
            return Poll::Ready(None);
        }
        if self.read.is_none() {
            let rx = self
                .rx
                .as_deref_mut()
                .expect("a stream that has not ended has a reader");
            // SAFETY: `*rx` is boxed, so it stays at this address. `read` is dropped before `rx`
            // in every path: `end` drops it first, the field order drops it first, and `rx` isn't
            // replaced while a read is in flight.
            let rx: &'static mut StreamReader<T> = unsafe { &mut *std::ptr::from_mut(rx) };
            let mut buffer = std::mem::take(&mut self.spare);
            buffer.reserve(self.capacity);
            self.read = Some(Box::pin(rx.read(buffer)));
        }
        let read = self.read.as_mut().expect("a read is in flight");
        let (result, values) = ready!(read.as_mut().poll(cx));
        self.read = None;
        Poll::Ready(self.finish(result, values))
    }

    /// Cancel the read in flight, if any, and return the values it read before it was cancelled,
    /// or `None` if the stream ended. The stream stays usable.
    pub(crate) fn cancel(&mut self) -> Option<Vec<T>> {
        let mut read = self.read.take()?;
        let (result, values) = read.as_mut().cancel();
        drop(read);
        self.finish(result, values)
    }

    /// Record the result of a completed or cancelled read. Returns `values`, or `None` if the
    /// stream ended and `values` is empty.
    fn finish(&mut self, result: StreamResult, values: Vec<T>) -> Option<Vec<T>> {
        if result == StreamResult::Dropped {
            self.eof = true;
            self.rx = None;
            if values.is_empty() {
                return None;
            }
        }
        Some(values)
    }

    /// Keep `buffer`, returned by [`ReadPump::poll_read`], for the next read.
    pub(crate) fn reuse(&mut self, mut buffer: Vec<T>) {
        buffer.clear();
        self.spare = buffer;
    }
}

/// The queued output of a p3 byte stream and its in-flight write, polled like [`ReadPump`]. A
/// write in flight can be cancelled with [`WritePump::cancel`], which keeps the stream and the
/// bytes that weren't written.
pub(crate) struct WritePump {
    /// The write in flight. It borrows `*tx`, so it is declared first, which drops it first.
    write: Option<PendingWrite>,
    /// The writing end, boxed so that its address stays the same while `write` borrows it. `None`
    /// once the reading end was dropped, and after [`WritePump::end`].
    tx: Option<Box<StreamWriter<u8>>>,
    /// Bytes that an earlier write didn't write. They precede `queued`.
    rest: Option<WriteBuffer>,
    /// Bytes not yet passed to a write.
    queued: Vec<u8>,
    /// How long the writes cancelled since bytes were last accepted were in flight, in total.
    waited: Duration,
    /// Set once no bytes were accepted for [`WRITE_TIMEOUT`]. The stream is ended then.
    stalled: bool,
    /// The waker of the running-mode future's last poll.
    pub(crate) driver: Option<Waker>,
}

impl WritePump {
    pub(crate) fn new(tx: StreamWriter<u8>) -> Self {
        Self {
            write: None,
            tx: Some(Box::new(tx)),
            rest: None,
            queued: Vec::new(),
            waited: Duration::ZERO,
            stalled: false,
            driver: None,
        }
    }

    /// The buffer to append outgoing bytes to, or `None` once the stream is closed.
    fn queue(&mut self) -> Option<&mut Vec<u8>> {
        self.tx.is_some().then_some(&mut self.queued)
    }

    /// Whether bytes are queued or a write is in flight.
    fn is_busy(&self) -> bool {
        self.write.is_some() || self.rest.is_some() || !self.queued.is_empty()
    }

    /// Poll the in-flight write with `cx`, and write queued bytes until none are left. Queued
    /// bytes are discarded once the reading end was dropped. If writes in flight for
    /// [`WRITE_TIMEOUT`] in total accepted no bytes, the stream is ended and `stalled` is set.
    pub(crate) fn poll_flush(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        while self.is_busy() {
            let mut pending = match self.write.take() {
                Some(pending) => pending,
                None => self.start_write(),
            };
            if let Poll::Ready((result, buffer)) = pending.write.as_mut().poll(cx) {
                self.finish(pending, result, buffer);
                continue;
            }
            let timed_out = pending.timeout.as_mut().poll(cx);
            self.write = Some(pending);
            ready!(timed_out);
            eprintln!(
                "debugger: ended the connection: a write accepted no bytes for {} s",
                WRITE_TIMEOUT.as_secs()
            );
            self.stalled = true;
            self.end();
        }
        Poll::Ready(())
    }

    /// Returns a write of `rest`, or of the queued bytes if there is no `rest`.
    fn start_write(&mut self) -> PendingWrite {
        let tx = self
            .tx
            .as_deref_mut()
            .expect("a stream with bytes to write has a writer");
        // SAFETY: `*tx` is boxed, so it stays at this address. `write` is dropped before `tx` in
        // every path: `end` drops it first, the field order drops it first, and `tx` isn't
        // replaced while a write is in flight.
        let tx: &'static mut StreamWriter<u8> = unsafe { &mut *std::ptr::from_mut(tx) };
        let write = match self.rest.take() {
            Some(rest) => tx.write_buf(rest),
            None => tx.write(std::mem::take(&mut self.queued)),
        };
        PendingWrite {
            write: Box::pin(write),
            started: Instant::now(),
            timeout: Box::pin(platform::clock::sleep(
                WRITE_TIMEOUT.saturating_sub(self.waited),
            )),
        }
    }

    /// Cancel the write in flight, if any. The next [`WritePump::poll_flush`] writes the bytes it
    /// didn't write.
    pub(crate) fn cancel(&mut self) {
        if let Some(mut pending) = self.write.take() {
            let (result, buffer) = pending.write.as_mut().cancel();
            self.finish(pending, result, buffer);
        }
    }

    /// Record the result of `pending`, which completed or was cancelled, and keep the bytes left
    /// in `buffer`. Ends the stream if the reading end was dropped.
    fn finish(&mut self, pending: PendingWrite, result: StreamResult, buffer: WriteBuffer) {
        let in_flight = Instant::now().saturating_duration_since(pending.started);
        drop(pending);
        match result {
            StreamResult::Complete(_) => self.waited = Duration::ZERO,
            StreamResult::Cancelled => self.waited += in_flight,
            StreamResult::Dropped => return self.end(),
        }
        if buffer.remaining() > 0 {
            self.rest = Some(buffer);
        }
    }

    /// Drop the writing end, which ends the stream. A write in flight is cancelled, and bytes not
    /// yet written are discarded.
    fn end(&mut self) {
        self.write = None;
        self.tx = None;
        self.rest = None;
        self.queued.clear();
    }
}

/// A DAP connection over a p3 byte stream in each direction.
pub(crate) struct PumpConnection {
    read: RefCell<ReadPump<u8>>,
    write: RefCell<WritePump>,
    framer: RefCell<Framer>,
    sequencer: RefCell<Sequencer>,
    /// Framed incoming messages in arrival order.
    messages: RefCell<VecDeque<String>>,
    /// Set by `close`. Later outgoing messages are discarded.
    closed: Cell<bool>,
    /// The number of `output` events discarded since the last notice (see `send`).
    discarded_output: Cell<usize>,
    /// Resolves once the host has handled every byte of the outgoing stream after it ended.
    /// Taken by `close`.
    written: RefCell<Option<LocalFuture<'static>>>,
    /// Values held for the connection's lifetime: the input stream's result future, and the
    /// socket of a TCP connection.
    _resources: Box<dyn Any>,
}

impl PumpConnection {
    /// A connection that reads from `rx` and writes to `tx`. `written` resolves once the host
    /// has handled every byte written to `tx` after `tx` was dropped. `resources` is held until
    /// the connection is dropped.
    pub(crate) fn new(
        rx: StreamReader<u8>,
        tx: StreamWriter<u8>,
        written: impl Future<Output = ()> + 'static,
        resources: impl Any,
    ) -> Self {
        Self {
            read: RefCell::new(ReadPump::new(rx, READ_CAPACITY)),
            write: RefCell::new(WritePump::new(tx)),
            framer: RefCell::default(),
            sequencer: RefCell::default(),
            messages: RefCell::default(),
            closed: Cell::new(false),
            discarded_output: Cell::new(0),
            written: RefCell::new(Some(Box::pin(written))),
            _resources: Box::new(resources),
        }
    }

    /// Poll the write pump, then read until a message is framed or the input ended. No read is
    /// started while a framed message is queued. A malformed message is discarded. A frame error
    /// for which [`dap_framing::FrameError::ends_input`] is `true` ends the input instead. Both
    /// are reported on stderr.
    fn poll_framed(&self, cx: &mut Context<'_>) -> Poll<()> {
        let _ = self.poll_write(cx);
        loop {
            if !self.messages.borrow().is_empty() {
                return Poll::Ready(());
            }
            let Some(bytes) = ready!(self.read.borrow_mut().poll_read(cx)) else {
                return Poll::Ready(());
            };
            self.frame(bytes);
        }
    }

    /// Pass `bytes` to the framer, and queue the messages it frames. A malformed message is
    /// discarded, and one for which [`dap_framing::FrameError::ends_input`] is `true` ends the
    /// input, as described for [`PumpConnection::poll_framed`].
    fn frame(&self, bytes: Vec<u8>) {
        let mut framer = self.framer.borrow_mut();
        framer.push(&bytes);
        self.read.borrow_mut().reuse(bytes);
        loop {
            match framer.next_message() {
                Ok(Some(message)) => self.messages.borrow_mut().push_back(message),
                Ok(None) => break,
                Err(error) if error.ends_input() => {
                    eprintln!("debugger: ended the connection: {error}");
                    self.read.borrow_mut().end();
                    break;
                }
                Err(error) => eprintln!("debugger: discarded a malformed DAP message: {error}"),
            }
        }
    }

    /// Poll the write pump with `cx`. Once a write stalled (see [`WritePump::poll_flush`]), the
    /// input ends as well.
    fn poll_write(&self, cx: &mut Context<'_>) -> Poll<()> {
        let mut write = self.write.borrow_mut();
        let flushed = write.poll_flush(cx);
        if write.stalled {
            self.read.borrow_mut().end();
        }
        flushed
    }

    /// Wake the running-mode future, whose read or write a blocking call may have polled last.
    fn wake_driver(&self) {
        let read = self.read.borrow_mut().driver.take();
        let write = self.write.borrow_mut().driver.take();
        for waker in [read, write].into_iter().flatten() {
            waker.wake();
        }
    }
}

impl Connection for PumpConnection {
    /// Blocks the instance in `block_on` until a message arrives or the input ended. Then a write
    /// still in flight is cancelled, and the next poll of the write pump continues it.
    fn recv_blocking(&self) -> Option<String> {
        if let Some(message) = self.messages.borrow_mut().pop_front() {
            return Some(message);
        }
        block_on(async {
            poll_fn(|cx| self.poll_framed(cx)).await;
            self.write.borrow_mut().cancel();
        });
        self.wake_driver();
        self.messages.borrow_mut().pop_front()
    }

    /// Blocks the instance in `block_on` until a message arrives, the input ended, or `timeout`
    /// elapsed. Then a read still in flight is cancelled, and the bytes it read are framed. A
    /// write still in flight is cancelled too, and the next poll of the write pump continues it.
    fn recv_timeout(&self, timeout: Duration) -> Received {
        if let Some(message) = self.messages.borrow_mut().pop_front() {
            return Received::Message(message);
        }
        // `block_on` doesn't return while an operation it polled is pending, so the read and the
        // write are cancelled inside it.
        block_on(async {
            if within(timeout, poll_fn(|cx| self.poll_framed(cx)))
                .await
                .is_none()
            {
                let cancelled = self.read.borrow_mut().cancel();
                if let Some(bytes) = cancelled {
                    self.frame(bytes);
                }
            }
            self.write.borrow_mut().cancel();
        });
        self.wake_driver();
        self.try_recv()
    }

    fn try_recv(&self) -> Received {
        match self.messages.borrow_mut().pop_front() {
            Some(message) => Received::Message(message),
            None if self.read.borrow().eof() => Received::Closed,
            None => Received::Empty,
        }
    }

    /// Records the polling task's waker in both pumps, and writes queued messages while it
    /// waits.
    fn ready(&self) -> LocalFuture<'_> {
        Box::pin(poll_fn(|cx| {
            self.read.borrow_mut().driver = Some(cx.waker().clone());
            self.write.borrow_mut().driver = Some(cx.waker().clone());
            self.poll_framed(cx)
        }))
    }

    /// Queue an outgoing message and wake the running-mode future. Messages sent after `close`,
    /// or after the reading end of the outgoing stream was dropped, are discarded.
    ///
    /// The queue is written only while the running-mode future or a blocking call polls it. While
    /// more than [`MAX_QUEUED_BYTES`] are queued, `output` events are discarded and counted. The
    /// next message sent once the queue holds less than half of that is preceded by an `output`
    /// event that gives the number of discarded events.
    fn send(&self, body: String) {
        if self.closed.get() {
            return;
        }
        let driver = {
            let mut write = self.write.borrow_mut();
            let Some(queued) = write.queue() else {
                return;
            };
            if queued.len() > MAX_QUEUED_BYTES && is_output_event(&body) {
                self.discarded_output.set(self.discarded_output.get() + 1);
                return;
            }
            let discarded = self.discarded_output.get();
            if discarded > 0 && queued.len() < MAX_QUEUED_BYTES / 2 {
                self.discarded_output.set(0);
                let notice = crate::session::output_event(
                    "console",
                    &format!(
                        "{discarded} output events were discarded because the client didn't read \
                         them in time\n"
                    ),
                );
                let notice = self.sequencer.borrow_mut().stamp(&notice);
                write_message(&mut *queued, &notice).expect("writing to a `Vec` succeeds");
            }
            let body = self.sequencer.borrow_mut().stamp(&body);
            write_message(queued, &body).expect("writing to a `Vec` succeeds");
            write.driver.take()
        };
        if let Some(driver) = driver {
            driver.wake();
        }
    }

    /// Blocks the instance in `block_on` until every queued message is written, the
    /// reading end of the outgoing stream was dropped, or a write stalled (see
    /// [`WritePump::poll_flush`]).
    fn flush(&self) {
        if !self.write.borrow().is_busy() {
            return;
        }
        block_on(poll_fn(|cx| self.poll_write(cx)));
        self.wake_driver();
    }

    /// Blocks the instance in `block_on` until the host has handled every outgoing
    /// byte, or for at most [`WRITE_TIMEOUT`]. If a write stalled, this doesn't wait for the host.
    /// Does nothing after the first call.
    fn close(&self, last: Vec<String>) {
        if self.closed.get() {
            return;
        }
        for body in last {
            self.send(body);
        }
        self.closed.set(true);
        let written = self.written.borrow_mut().take();
        block_on(async {
            let flushed = within(WRITE_TIMEOUT, async {
                poll_fn(|cx| self.poll_write(cx)).await;
                let stalled = self.write.borrow().stalled;
                self.write.borrow_mut().end();
                if let Some(written) = written.filter(|_| !stalled) {
                    written.await;
                }
            })
            .await;
            if flushed.is_none() {
                eprintln!(
                    "debugger: closing the connection timed out after {} s",
                    WRITE_TIMEOUT.as_secs()
                );
                // `block_on` doesn't return while an operation it polled is pending, so
                // the write in flight is cancelled here.
                self.write.borrow_mut().end();
            }
        });
        self.wake_driver();
    }
}

/// Returns the output of `future`, or `None` if it didn't complete within `timeout`.
pub(crate) async fn within<T>(timeout: Duration, future: impl Future<Output = T>) -> Option<T> {
    let mut future = pin!(future);
    let mut sleep = pin!(platform::clock::sleep(timeout));
    poll_fn(|cx| {
        if let Poll::Ready(output) = future.as_mut().poll(cx) {
            return Poll::Ready(Some(output));
        }
        sleep.as_mut().poll(cx).map(|()| None)
    })
    .await
}

/// Whether `body` is a DAP `output` event.
fn is_output_event(body: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(body)
        .is_ok_and(|message| message["type"] == "event" && message["event"] == "output")
}
