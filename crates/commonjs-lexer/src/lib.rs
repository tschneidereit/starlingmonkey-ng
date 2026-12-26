// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Finds the names a CommonJS module exports by reading its source, with
//! [merve](https://github.com/nodejs/merve), the lexer Node.js uses.

use std::ffi::{c_char, c_void};
use std::marker::PhantomData;

/// `merve_string`
#[repr(C)]
struct MerveString {
    data: *const c_char,
    length: usize,
}

unsafe extern "C" {
    fn merve_parse_commonjs(
        input: *const c_char,
        length: usize,
        out_err: *mut c_void,
    ) -> *mut c_void;
    fn merve_free(result: *mut c_void);
    fn merve_get_exports_count(result: *mut c_void) -> usize;
    fn merve_get_reexports_count(result: *mut c_void) -> usize;
    fn merve_get_export_name(result: *mut c_void, index: usize) -> MerveString;
    fn merve_get_reexport_name(result: *mut c_void, index: usize) -> MerveString;
}

/// The result of lexing a source, which the names point into.
struct Analysis<'a> {
    /// A handle from `merve_parse_commonjs`, or null if the memory for it couldn't be allocated.
    handle: *mut c_void,
    source: PhantomData<&'a str>,
}

impl<'a> Analysis<'a> {
    fn new(source: &'a str) -> Self {
        // SAFETY: the pointer and length are those of `source`, which outlives `self`. A null
        // error location is allowed.
        let handle = unsafe {
            merve_parse_commonjs(source.as_ptr().cast(), source.len(), std::ptr::null_mut())
        };
        Analysis {
            handle,
            source: PhantomData,
        }
    }

    /// The `count` strings that `get` returns.
    fn names(
        &self,
        count: unsafe extern "C" fn(*mut c_void) -> usize,
        get: unsafe extern "C" fn(*mut c_void, usize) -> MerveString,
    ) -> Vec<String> {
        // SAFETY: the functions accept the handle, including a null one.
        let count = unsafe { count(self.handle) };
        (0..count)
            .filter_map(|index| {
                // SAFETY: as above, and `index` is in range.
                let name = unsafe { get(self.handle, index) };
                if name.data.is_null() {
                    return None;
                }
                // SAFETY: the string is valid while the handle and the source are.
                let bytes = unsafe { std::slice::from_raw_parts(name.data.cast(), name.length) };
                Some(String::from_utf8_lossy(bytes).into_owned())
            })
            .collect()
    }
}

impl Drop for Analysis<'_> {
    fn drop(&mut self) {
        // SAFETY: the handle isn't used afterwards. A null one is allowed.
        unsafe { merve_free(self.handle) };
    }
}

/// The names that [`lex`] found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Exports {
    /// The exported names, without duplicates.
    pub names: Vec<String>,
    /// The specifiers of the modules whose exports the module exports too, as with
    /// `module.exports = require("x")`.
    pub reexports: Vec<String>,
}

/// Find the exports of a CommonJS module in its `source`, without running it. Finds none in a source
/// that the lexer can't process, such as one with ES module syntax.
pub fn lex(source: &str) -> Exports {
    let analysis = Analysis::new(source);
    Exports {
        names: analysis.names(merve_get_exports_count, merve_get_export_name),
        reexports: analysis.names(merve_get_reexports_count, merve_get_reexport_name),
    }
}
