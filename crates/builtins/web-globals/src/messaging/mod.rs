// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! [Channel messaging](https://html.spec.whatwg.org/multipage/web-messaging.html#channel-messaging)
//! and [broadcasting](https://html.spec.whatwg.org/multipage/web-messaging.html#broadcasting-to-other-browsing-contexts)
//! within one global: `MessageChannel`, `MessagePort` and `BroadcastChannel`.

pub mod broadcast_channel;
pub mod message_channel;
pub mod message_port;

use js::error::ExnThrown;
use js::gc::scope::Scope;
use js::structured_clone::CloneError;
use js::Object;

use crate::dom_exception::throw_dom_exception;

/// Throw `error` of a serialization or deserialization: a "`DataCloneError`" `DOMException` for a
/// value that can't be cloned, or the exception already thrown.
fn throw_clone_error(scope: &Scope<'_>, error: CloneError) -> ExnThrown {
    match error {
        CloneError::Thrown(thrown) => thrown,
        CloneError::DataClone(message) => throw_dom_exception(scope, "DataCloneError", &message),
    }
}

pub fn add_to_global(scope: &Scope<'_>, global: Object<'_>) {
    message_port::MessagePort::add_to_global(scope, global);
    message_channel::MessageChannel::add_to_global(scope, global);
    broadcast_channel::BroadcastChannel::add_to_global(scope, global);
    broadcast_channel::ChannelRegistry::add_to_global(scope, global);
}
