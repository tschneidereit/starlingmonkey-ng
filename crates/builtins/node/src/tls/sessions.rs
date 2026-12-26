// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The sessions that JavaScript holds for a later connection to resume.
//!
//! A session holds references to the verifier and the certificates it was created with, so it can't
//! be turned into bytes. The `Buffer` JavaScript gets for a session is a random name for it instead,
//! which only this instance can resume.

use std::cell::RefCell;
use std::collections::VecDeque;

use platform::tls::Resumable;

/// The number of random bytes in the name of a session.
const NAME_LENGTH: usize = 32;

/// The maximum number of sessions that are kept. A new session replaces the oldest one.
const MAX_SESSIONS: usize = 256;

struct Stored {
    name: [u8; NAME_LENGTH],
    /// The host whose identity was checked for the session.
    host: String,
    session: Resumable,
}

js::instance_local! {
    static SESSIONS: RefCell<VecDeque<Stored>> = const { RefCell::new(VecDeque::new()) };
}

/// Keep `session` for `host`, and return its name.
pub(super) fn store(host: &str, session: Resumable) -> Vec<u8> {
    let mut name = [0; NAME_LENGTH];
    platform::random::fill(&mut name);
    SESSIONS.with_borrow_mut(|sessions| {
        if sessions.len() == MAX_SESSIONS {
            sessions.pop_front();
        }
        sessions.push_back(Stored {
            name,
            host: host.to_string(),
            session,
        });
    });
    name.to_vec()
}

/// Remove the session named `name` and return it, if it is kept and was stored for `host`.
pub(super) fn take(name: &[u8], host: &str) -> Option<Resumable> {
    SESSIONS.with_borrow_mut(|sessions| {
        let index = sessions
            .iter()
            .position(|stored| stored.name == name && stored.host == host)?;
        sessions.remove(index).map(|stored| stored.session)
    })
}

/// Forget all sessions.
pub(super) fn clear() {
    SESSIONS.with_borrow_mut(VecDeque::clear);
}
