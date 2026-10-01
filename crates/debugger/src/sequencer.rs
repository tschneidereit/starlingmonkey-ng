// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The `seq` numbers of outgoing DAP messages.

/// Assigns the `seq` of outgoing messages, which DAP requires to count up from 1 across all
/// messages an adapter sends.
#[derive(Default)]
pub struct Sequencer {
    last: u64,
}

impl Sequencer {
    /// Add `seq`, set to the next number, as the first member of `body`, a JSON object without a
    /// `seq` member. `body` is not parsed. A body that does not start with `{` is returned
    /// unchanged.
    pub fn stamp(&mut self, body: &str) -> String {
        let Some(members) = body.strip_prefix('{') else {
            return body.to_string();
        };
        self.last += 1;
        let separator = if members.trim_start().starts_with('}') {
            ""
        } else {
            ","
        };
        format!("{{\"seq\":{}{separator}{members}", self.last)
    }
}
