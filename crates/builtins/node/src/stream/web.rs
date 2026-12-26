// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! `node:stream/web`. Its classes are those of the globals.
//! See <https://nodejs.org/api/webstreams.html>.

use js::gc::scope::Scope;
use js::prelude::HandleValue;
use js::Object;
use web_streams::readable::readable_stream::ReadableStream;

use crate::errors::{validate_boolean, NodeError, Thrown};

#[core_runtime::jsmodule(node_args, name = "node:stream/web", default_namespace)]
pub mod module {
    use super::*;

    /// Tee `stream` into two branches. If `cloneForBranch2` is `true`, the second branch gets
    /// clones of the chunks.
    #[function(name = "ReadableStreamTee", length = 1)]
    pub fn readable_stream_tee<'s>(
        scope: &'s Scope<'_>,
        stream: HandleValue<'_>,
        clone_for_branch2: Option<HandleValue<'_>>,
    ) -> Result<Vec<ReadableStream<'s>>, Thrown> {
        let object = Object::from_raw_value(scope, *stream)
            .ok()
            .and_then(|object| object.cast::<ReadableStream>().ok());
        let Some(object) = object else {
            let expected = "an instance of ReadableStream";
            return Err(NodeError::invalid_arg_type(scope, "stream", expected, stream).into());
        };
        let clone = match clone_for_branch2.filter(|value| !value.is_undefined()) {
            Some(value) => validate_boolean(scope, value, "cloneForBranch2")?,
            None => false,
        };
        let (first, second) = object.tee(scope, clone)?;
        Ok(vec![first, second])
    }
}
