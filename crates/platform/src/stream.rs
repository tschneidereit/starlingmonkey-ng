// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Pumps for WASIp3 streams: an in-flight read or write kept in a slot that any task can poll.
//!
//! A p3 operation is registered with the task that polled it last, so a read or write that a
//! blocking call polls from inside [`block_on`](crate::block_on) moves to that call's task. The
//! pumps record the waker of the last non-blocking poll in `driver`, which a caller wakes after a
//! blocking poll so that task polls the operation again.

use std::future::Future;
use std::pin::Pin;
use std::task::{ready, Context, Poll, Waker};
use std::time::Duration;

use wit_bindgen::rt::async_support::StreamVtable;
use wit_bindgen::{AbiBuffer, StreamRead, StreamReader, StreamResult, StreamWrite, StreamWriter};

use crate::clock::{sleep, Instant};

/// The bytes of a write, and how many of them were written.
type WriteBuffer = AbiBuffer<&'static StreamVtable<u8>>;

/// A write in flight.
struct PendingWrite {
    write: Pin<Box<StreamWrite<'static, u8>>>,
    started: Instant,
    /// Resolves once no bytes were accepted for the pump's `timeout`, if it has one.
    timeout: Option<Pin<Box<dyn Future<Output = ()>>>>,
}

/// The in-flight read of a p3 stream. It can be cancelled with [`ReadPump::cancel`], which keeps
/// the stream.
pub struct ReadPump<T: 'static> {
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
    /// The waker of the last non-blocking poll.
    pub driver: Option<Waker>,
}

impl<T: 'static> ReadPump<T> {
    /// A pump reading at most `capacity` values per read from `rx`.
    pub fn new(rx: StreamReader<T>, capacity: usize) -> Self {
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
    pub fn eof(&self) -> bool {
        self.eof
    }

    /// Drop the reading end and any read in flight. The pump then reports the stream ended.
    pub fn end(&mut self) {
        self.read = None;
        self.rx = None;
        self.eof = true;
    }

    /// Poll the in-flight read with `cx`, starting one if none is in flight. Returns the values
    /// read, which may be empty, or `None` once the stream ended. Passing the returned buffer to
    /// [`ReadPump::reuse`] lets the next read use it.
    pub fn poll_read(&mut self, cx: &mut Context<'_>) -> Poll<Option<Vec<T>>> {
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
            buffer.reserve_exact(self.capacity);
            self.read = Some(Box::pin(rx.read(buffer)));
        }
        let read = self.read.as_mut().expect("a read is in flight");
        let (result, values) = ready!(read.as_mut().poll(cx));
        self.read = None;
        Poll::Ready(self.finish(result, values))
    }

    /// Cancel the read in flight, if any, and return the values it read before it was cancelled,
    /// or `None` if the stream ended. The stream stays usable.
    pub fn cancel(&mut self) -> Option<Vec<T>> {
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
    pub fn reuse(&mut self, mut buffer: Vec<T>) {
        buffer.clear();
        self.spare = buffer;
    }
}

/// The queued output of a p3 byte stream and its in-flight write. The write can be cancelled with
/// [`WritePump::cancel`], which keeps the stream and the bytes that weren't written.
pub struct WritePump {
    /// The write in flight. It borrows `*tx`, so it is declared first, which drops it first.
    write: Option<PendingWrite>,
    /// The writing end, boxed so that its address stays the same while `write` borrows it. `None`
    /// once the reading end was dropped, and after [`WritePump::end`].
    tx: Option<Box<StreamWriter<u8>>>,
    /// Bytes that an earlier write didn't write. They precede `queued`.
    rest: Option<WriteBuffer>,
    /// Bytes not yet passed to a write.
    queued: Vec<u8>,
    /// How long writes can be in flight without bytes being accepted before the stream is ended.
    timeout: Option<Duration>,
    /// How long the writes cancelled since bytes were last accepted were in flight, in total.
    waited: Duration,
    /// Set once no bytes were accepted for `timeout`. The stream is ended then.
    stalled: bool,
    /// The waker of the last non-blocking poll.
    pub driver: Option<Waker>,
}

impl WritePump {
    /// A pump writing to `tx`. If `timeout` is `Some`, the stream is ended once writes in flight
    /// for that long in total accepted no bytes.
    pub fn new(tx: StreamWriter<u8>, timeout: Option<Duration>) -> Self {
        Self {
            write: None,
            tx: Some(Box::new(tx)),
            rest: None,
            queued: Vec::new(),
            timeout,
            waited: Duration::ZERO,
            stalled: false,
            driver: None,
        }
    }

    /// The buffer to append outgoing bytes to, or `None` once the stream is closed.
    pub fn queue(&mut self) -> Option<&mut Vec<u8>> {
        self.tx.is_some().then_some(&mut self.queued)
    }

    /// Whether bytes are queued or a write is in flight.
    pub fn is_busy(&self) -> bool {
        self.write.is_some() || self.rest.is_some() || !self.queued.is_empty()
    }

    /// Whether writes timed out, which ended the stream.
    pub fn stalled(&self) -> bool {
        self.stalled
    }

    /// Poll the in-flight write with `cx`, and write queued bytes until none are left. Queued
    /// bytes are discarded once the reading end was dropped or writes timed out.
    pub fn poll_flush(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        while self.is_busy() {
            let mut pending = match self.write.take() {
                Some(pending) => pending,
                None => self.start_write(),
            };
            if let Poll::Ready((result, buffer)) = pending.write.as_mut().poll(cx) {
                self.finish(pending, result, buffer);
                continue;
            }
            let timed_out = match &mut pending.timeout {
                Some(timeout) => timeout.as_mut().poll(cx),
                None => Poll::Pending,
            };
            self.write = Some(pending);
            ready!(timed_out);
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
        let waited = self.waited;
        PendingWrite {
            write: Box::pin(write),
            started: Instant::now(),
            timeout: self
                .timeout
                .map(|timeout| Box::pin(sleep(timeout.saturating_sub(waited))) as _),
        }
    }

    /// Cancel the write in flight, if any. The next [`WritePump::poll_flush`] writes the bytes it
    /// didn't write.
    pub fn cancel(&mut self) {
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
    pub fn end(&mut self) {
        self.write = None;
        self.tx = None;
        self.rest = None;
        self.queued.clear();
    }
}
