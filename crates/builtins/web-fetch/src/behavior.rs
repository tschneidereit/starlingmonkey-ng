// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The parts of `fetch` that the standard leaves to the implementation.

use compression::ZlibError;
use js::error::{ExnThrown, ThrowException, TypeError};
use js::gc::scope::Scope;
use js::prelude::HandleValue;
use js::Object;
use platform::http::{Error, Trailers};
use url::Url;

/// Why a `fetch` failed with a `network error`.
pub struct NetworkError {
    /// The URL that couldn't be fetched, which is the redirect target if a redirect was followed.
    pub url: Url,
    pub error: Error,
}

/// Why the body of a request or response couldn't be read.
pub enum BodyError {
    /// The host failed to deliver it.
    Host(Error),
    /// It isn't in the format that its `Content-Encoding` names.
    Encoding(ZlibError),
    /// There was no memory for it.
    NoMemory,
}

impl std::fmt::Display for BodyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BodyError::Host(error) => write!(f, "the body could not be read: {error}"),
            BodyError::Encoding(error) => {
                write!(f, "the body could not be decoded: {}", error.message)
            }
            BodyError::NoMemory => write!(f, "there is no memory for the body"),
        }
    }
}

impl From<Error> for BodyError {
    fn from(error: Error) -> Self {
        BodyError::Host(error)
    }
}

/// A request that `fetch` is about to send.
pub struct RequestHead<'a> {
    pub url: &'a Url,
    pub method: &'a str,
    /// The headers, including those that `fetch` adds.
    pub headers: &'a [(String, String)],
    pub has_body: bool,
}

/// The progress of a request, reported to its observer. `Completed`, `Failed` and `Aborted` end the
/// request. An observer ignores the events after that.
pub enum RequestEvent<'a> {
    /// The request is passed to the host next. The observer can change `headers`, which are sent.
    Sending {
        headers: &'a mut Vec<(String, String)>,
    },
    /// The whole body was read. For a streamed body, this can precede `Sending`.
    BodySent,
    /// The head of the response was received.
    Response {
        status: u16,
        reason: &'a str,
        headers: &'a [(String, String)],
    },
    /// The whole response was received, or its body isn't needed.
    Completed(&'a Trailers),
    /// The request failed with the value that [`Behavior::throw_network_error`] threw.
    Failed(HandleValue<'a>),
    /// The request was aborted with the reason, or the body of its response was cancelled.
    Aborted(HandleValue<'a>),
}

/// The implementation-defined behavior of `fetch`.
#[derive(Clone, Copy)]
pub struct Behavior {
    /// The default `User-Agent` value.
    pub user_agent: &'static str,
    /// Whether requests have an `Accept-Language` of `*` by default, and a `Sec-Fetch-Mode`.
    pub fetch_metadata: bool,
    /// Whether `statusText` is the reason phrase that the host reports for a response. It is empty
    /// otherwise.
    pub reason_phrases: bool,
    /// Throws the error with which `fetch` rejects its promise.
    pub throw_network_error: fn(&Scope<'_>, NetworkError) -> ExnThrown,
    /// Throws the error for a body that couldn't be read.
    pub throw_body_error: fn(&Scope<'_>, BodyError) -> ExnThrown,
    /// Returns the observer of a request, or `None` if it isn't observed. Called during the
    /// `fetch` call, and again for each redirect that is followed.
    pub observe_request:
        for<'s> fn(&'s Scope<'_>, RequestHead<'_>) -> Result<Option<Object<'s>>, ExnThrown>,
    /// Reports the progress of a request to its observer.
    pub request_event: fn(&Scope<'_>, Object<'_>, RequestEvent<'_>) -> Result<(), ExnThrown>,
}

const DEFAULT_BEHAVIOR: Behavior = Behavior {
    user_agent: "StarlingMonkey",
    fetch_metadata: false,
    reason_phrases: false,
    throw_network_error: |scope, NetworkError { error, .. }| {
        TypeError(format!("Failed to fetch: {error}")).throw(scope)
    },
    throw_body_error: |scope, error| TypeError(error.to_string()).throw(scope),
    observe_request: |_, _| Ok(None),
    request_event: |_, _, _| Ok(()),
};

js::instance_local! {
    static BEHAVIOR: std::cell::Cell<Behavior> = const { std::cell::Cell::new(DEFAULT_BEHAVIOR) };
}

/// Replace the behavior of `fetch` in this runtime.
pub fn set_behavior(behavior: Behavior) {
    BEHAVIOR.with(|cell| cell.set(behavior));
}

pub(crate) fn behavior() -> Behavior {
    BEHAVIOR.with(std::cell::Cell::get)
}

/// Throw the error for a body that couldn't be read.
pub(crate) fn throw_body_error(scope: &Scope<'_>, error: impl Into<BodyError>) -> ExnThrown {
    (behavior().throw_body_error)(scope, error.into())
}
