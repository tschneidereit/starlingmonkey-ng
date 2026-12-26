// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! `node:worker_threads`. Workers aren't implemented, only `markAsUncloneable`, and the classes and
//! functions that the module's stub takes from the globals. See
//! <https://nodejs.org/api/worker_threads.html>.

#[core_runtime::jsmodule(node_args, name = "node:worker_threads", default_namespace)]
pub mod module {
    use js::error::ExnThrown;
    use js::gc::scope::Scope;
    use js::prelude::HandleValue;
    use js::Object;

    /// <https://nodejs.org/api/worker_threads.html#workermarkasuncloneableobject>: make
    /// `structuredClone(object)` and `postMessage(object)` throw a `DataCloneError`. Has no effect
    /// on built-in objects such as arrays, `ArrayBuffer`s and `Buffer`s. Unlike in Node.js, an
    /// object that contains `object` can still be cloned.
    #[function(length = 1)]
    pub fn mark_as_uncloneable(
        scope: &Scope<'_>,
        object: Option<HandleValue<'_>>,
    ) -> Result<(), ExnThrown> {
        match object.map(|object| Object::from_raw_value(scope, *object)) {
            Some(Ok(object)) => js::structured_clone::mark_as_uncloneable(scope, object),
            _ => Ok(()),
        }
    }
}
