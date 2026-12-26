// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Reporting the progress of a request to the observer that [`Behavior::observe_request`] returned
//! for it.
//!
//! [`Behavior::observe_request`]: crate::behavior::Behavior::observe_request

use futures_lite::StreamExt;
use js::async_context::Snapshot;
use js::error::{ExnThrown, ThrowException};
use js::gc::handle::RootedHeap;
use js::gc::scope::Scope;
use js::promise::{FutureRef, PromiseFuture};
use js::{Object, Promise};
use platform::http::{
    BodyBytes, Error, IncomingBody, OutgoingBody, OutgoingBodyReceiver, Request, Response, Trailers,
};
use url::Url;
use web_globals::dom_exception::DOMExceptionError;
use web_streams::readable::native_byte_source::{ByteRead, ByteReader};

use crate::abort::{AbortFetchState, AbortFetchStateImpl};
use crate::behavior::{behavior, BodyError, NetworkError, RequestEvent, RequestHead};

/// The number of bytes that one read of an observed body requests.
const READ_BYTES: usize = 64 * 1024;

/// Report `event` to `observer`.
pub(crate) fn report(
    scope: &Scope<'_>,
    observer: Object<'_>,
    event: RequestEvent<'_>,
) -> Result<(), ExnThrown> {
    (behavior().request_event)(scope, observer, event)
}

/// The observation of a `fetch` call while its requests are sent. The call's [`AbortFetchState`]
/// holds the observer of the current request.
pub(crate) struct Observation {
    state: std::rc::Rc<RootedHeap<AbortFetchStateImpl>>,
    /// The async context of the `fetch` call.
    context: Snapshot,
}

impl Observation {
    /// The observation of the `fetch` call of `state`, if its request has an observer.
    pub(crate) fn of(scope: &Scope<'_>, state: AbortFetchState<'_>) -> Option<Self> {
        state.observer(scope)?;
        Some(Observation {
            state: std::rc::Rc::new(RootedHeap::new(state)),
            context: Snapshot::capture(),
        })
    }

    /// Run `f` with the state of the `fetch` call as a task of the event loop.
    async fn call<T: 'static>(
        &self,
        f: impl FnOnce(&Scope<'_>, AbortFetchState<'_>) -> Result<T, ExnThrown> + 'static,
    ) -> Result<T, Error> {
        let state = std::rc::Rc::clone(&self.state);
        core_runtime::event_loop::call_in_task(self.context.clone(), move |scope| {
            f(scope, state.get(scope))
        })
        .await
        .ok_or_else(|| Error::new("the observer of the request failed"))
    }

    /// Report that `request` is about to be sent, and replace its headers with those the observer
    /// changed.
    pub(crate) async fn sending(&self, request: &mut Request) -> Result<(), Error> {
        let mut headers = std::mem::take(&mut request.headers);
        // The end of a streamed body is reported by the pump that reads it.
        let whole = !matches!(request.body, OutgoingBody::Stream(_));
        request.headers = self
            .call(move |scope, state| {
                if let Some(observer) = state.observer(scope) {
                    let headers = &mut headers;
                    report(scope, observer, RequestEvent::Sending { headers })?;
                    if whole {
                        report(scope, observer, RequestEvent::BodySent)?;
                    }
                }
                Ok(headers)
            })
            .await?;
        Ok(())
    }

    /// Report `response`, a redirect whose body isn't read.
    pub(crate) async fn redirected(&self, response: &Response) -> Result<(), Error> {
        let status = response.status;
        let reason = response.reason.clone();
        let headers = response.headers.clone();
        self.call(move |scope, state| {
            let Some(observer) = state.observer(scope) else {
                return Ok(());
            };
            let event = RequestEvent::Response {
                status,
                reason: &reason,
                headers: &headers,
            };
            report(scope, observer, event)?;
            report(scope, observer, RequestEvent::Completed(&Vec::new()))
        })
        .await
    }

    /// Get an observer for `request`, which follows a redirect to `url`.
    pub(crate) async fn follow(&self, url: &Url, request: &Request) -> Result<(), Error> {
        let url = url.clone();
        let method = request.method.clone();
        let headers = request.headers.clone();
        let has_body = matches!(&request.body, OutgoingBody::Bytes(bytes) if !bytes.is_empty());
        self.call(move |scope, state| {
            let head = RequestHead {
                url: &url,
                method: &method,
                headers: &headers,
                has_body,
            };
            let observer = (behavior().observe_request)(scope, head)?;
            state.set_observer(observer);
            Ok(())
        })
        .await
    }
}

/// Throw the error for `failure` with which `fetch` rejects its promise, after reporting it to
/// `observer`.
pub(crate) fn throw_failure(
    scope: &Scope<'_>,
    observer: Option<Object<'_>>,
    failure: NetworkError,
) -> ExnThrown {
    let thrown = (behavior().throw_network_error)(scope, failure);
    let Some(observer) = observer else {
        return thrown;
    };
    let Some(error) = js::exception::take_pending(scope) else {
        // The script was terminated.
        return thrown;
    };
    if let Err(thrown) = report(scope, observer, RequestEvent::Failed(error)) {
        return thrown;
    }
    js::exception::throw_value(scope, error)
}

/// The body of a response as `fetch` received it.
pub(crate) enum ReceivedBody {
    /// The body, which the host delivers as it is read.
    Host(IncomingBody),
    /// The body of a response with an observer.
    Observed(ObservedBody),
}

impl ReceivedBody {
    /// Read the whole body.
    pub(crate) async fn read_all(self) -> Result<BodyBytes, BodyError> {
        match self {
            ReceivedBody::Host(body) => Ok(body.read_all().await?),
            ReceivedBody::Observed(mut body) => {
                let mut bytes = Vec::new();
                while let Some(chunk) = body.next_chunk().await? {
                    bytes
                        .try_reserve(chunk.len())
                        .map_err(|_| BodyError::NoMemory)?;
                    bytes.extend_from_slice(&chunk);
                }
                Ok(bytes.into())
            }
        }
    }

    /// Read the next bytes, or `Ok(None)` at the end of the body. `buf` can be used for them.
    pub(crate) async fn read_into(&mut self, buf: Vec<u8>) -> Result<Option<Vec<u8>>, Error> {
        match self {
            ReceivedBody::Host(body) => body.read_into(buf).await,
            ReceivedBody::Observed(body) => body.next_chunk().await,
        }
    }

    /// The body as one to send, unread.
    pub(crate) fn into_outgoing(self) -> OutgoingBody {
        match self {
            ReceivedBody::Host(body) => OutgoingBody::Host(body),
            ReceivedBody::Observed(body) => OutgoingBody::Stream(body.into_receiver()),
        }
    }
}

/// The body of a response with an observer.
///
/// A future of the event loop reads the body from the host into a channel, and waits while that is
/// full. The end of a body that fits into the channel is reported even if nothing reads it.
pub(crate) struct ObservedBody {
    chunks: OutgoingBodyReceiver,
    /// Dropping it ends the reading. After a message was sent, the reading ends only if the channel
    /// doesn't accept a chunk because its receiver was dropped.
    open: futures_channel::oneshot::Sender<()>,
}

/// How the reading of an [`ObservedBody`] ended.
enum BodyEnd {
    Complete(Trailers),
    Failed(Error),
    /// The body was dropped before its end.
    Dropped,
}

impl ObservedBody {
    /// Start reading `body`, the body of the response from `url`, whose end is reported to
    /// `observer`.
    pub(crate) fn new(
        scope: &Scope<'_>,
        mut body: IncomingBody,
        observer: Object<'_>,
        url: Url,
    ) -> Result<Self, ExnThrown> {
        let (mut sender, channel) = platform::http::body_channel();
        let OutgoingBody::Stream(chunks) = channel else {
            unreachable!("a body channel is a stream");
        };
        let (open, closed) = futures_channel::oneshot::channel::<()>();
        let acquire_interest =
            || core_runtime::event_loop::with_active_event_loop(|el| el.acquire_interest_handle());
        // The event loop is kept alive until the body ended or the channel is full.
        let mut interest = acquire_interest();
        let read = async move {
            loop {
                match body.read_into(Vec::with_capacity(READ_BYTES)).await {
                    Ok(Some(mut chunk)) => {
                        if chunk.len() * 2 < chunk.capacity() {
                            chunk.shrink_to_fit();
                        }
                        let Err(chunk) = sender.try_send_chunk(chunk) else {
                            continue;
                        };
                        drop(interest.take());
                        if !sender.send_chunk(chunk).await {
                            return BodyEnd::Dropped;
                        }
                        interest = acquire_interest();
                    }
                    Ok(None) => {
                        let trailers = body.take_trailers();
                        sender.set_trailers(trailers.clone());
                        return BodyEnd::Complete(trailers);
                    }
                    Err(error) => {
                        sender.fail(error.message.clone());
                        return BodyEnd::Failed(error);
                    }
                }
            }
        };
        let dropped = async move {
            if closed.await.is_ok() {
                std::future::pending::<()>().await;
            }
            BodyEnd::Dropped
        };
        let observer = RootedHeap::<js::object::Object>::new(observer);
        let end = PromiseFuture::with_settle(
            futures_lite::future::or(read, dropped),
            move |scope, end| {
                let observer = observer.get(scope);
                match end {
                    BodyEnd::Complete(trailers) => {
                        report(scope, observer, RequestEvent::Completed(&trailers))?;
                    }
                    BodyEnd::Failed(error) => {
                        let ExnThrown =
                            throw_failure(scope, Some(observer), NetworkError { url, error });
                        // The reader of the body gets a separate error.
                        js::exception::clear(scope);
                    }
                    BodyEnd::Dropped => {
                        let aborted =
                            DOMExceptionError::new("AbortError", "The operation was aborted.");
                        let ExnThrown = aborted.throw(scope);
                        let error = js::exception::take_pending(scope).ok_or(ExnThrown)?;
                        report(scope, observer, RequestEvent::Aborted(error))?;
                    }
                }
                Ok(js::prelude::HandleValue::undefined())
            },
        );
        let unreferenced = FutureRef::default();
        unreferenced.set_referenced(false);
        Promise::new_pending(scope)?.spawn_with_ref(end, unreferenced);
        Ok(ObservedBody { chunks, open })
    }

    /// The next chunk, or `Ok(None)` at the end of the body.
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, Error> {
        self.chunks.next().await.transpose()
    }

    /// The channel of the chunks.
    fn into_receiver(self) -> OutgoingBodyReceiver {
        let _ = self.open.send(());
        self.chunks
    }
}

impl ByteReader for ObservedBody {
    type Error = Error;

    async fn read(mut self, _buf: Vec<u8>) -> ByteRead<Self> {
        match self.next_chunk().await {
            Ok(Some(bytes)) => ByteRead::Bytes(self, bytes),
            Ok(None) => ByteRead::End,
            Err(error) => ByteRead::Failed(error),
        }
    }
}
