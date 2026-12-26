// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! `node:inspector` and `node:inspector/promises`, with the functions that applications call to find
//! out whether an inspector is active. An inspector can't be opened, so none is ever active. The
//! other exports are stubs. See <https://nodejs.org/api/inspector.html>.

use crate::errors::{ErrorKind, NodeError, Thrown};

#[core_runtime::jsmodule(node_args, name = "node:inspector", default_namespace)]
pub mod module {
    use super::*;

    /// <https://nodejs.org/api/inspector.html#inspectorurl>: returns `undefined`.
    pub fn url() {}

    /// <https://nodejs.org/api/inspector.html#inspectorclose>: does nothing.
    pub fn close() {}

    /// <https://nodejs.org/api/inspector.html#inspectorwaitfordebugger>: throws
    /// `ERR_INSPECTOR_NOT_ACTIVE`.
    pub fn wait_for_debugger() -> Result<(), Thrown> {
        let code = "ERR_INSPECTOR_NOT_ACTIVE";
        Err(NodeError::new(ErrorKind::Error, code, "Inspector is not active").into())
    }
}

#[core_runtime::jsmodule(node_args, name = "node:inspector/promises", default_namespace)]
pub mod promises {
    use super::*;

    /// See [`module::url`].
    pub fn url() {}

    /// See [`module::close`].
    pub fn close() {}

    /// See [`module::wait_for_debugger`].
    pub fn wait_for_debugger() -> Result<(), Thrown> {
        module::wait_for_debugger()
    }
}
