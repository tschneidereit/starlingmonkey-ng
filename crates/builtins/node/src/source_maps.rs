// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The setting that `module.setSourceMapsSupport` and `process.setSourceMapsEnabled` change. Source
//! maps aren't loaded, so stack traces aren't mapped even if the setting is enabled.

use std::cell::Cell;

use js::conversion::ToJSVal;
use js::error::ExnThrown;
use js::gc::scope::Scope;
use js::native::Value;
use js::prelude::HandleValue;
use js::Object;

use crate::errors::{validate_boolean, validate_plain_object, Thrown};

/// <https://nodejs.org/api/module.html#modulegetsourcemapssupport>
#[derive(Clone, Copy)]
struct SourceMapsSupport {
    enabled: bool,
    node_modules: bool,
    generated_code: bool,
}

js::instance_local! {
    static SUPPORT: Cell<SourceMapsSupport> = const {
        Cell::new(SourceMapsSupport {
            enabled: false,
            node_modules: false,
            generated_code: false,
        })
    };
}

/// A new frozen object with the setting, whose prototype is `null`.
pub(crate) fn support<'s>(scope: &'s Scope<'_>) -> Result<Object<'s>, ExnThrown> {
    let support = SUPPORT.get();
    let object = Object::new_with_null_prototype(scope)?;
    object.set_property(scope, c"enabled", support.enabled)?;
    object.set_property(scope, c"nodeModules", support.node_modules)?;
    object.set_property(scope, c"generatedCode", support.generated_code)?;
    object.freeze(scope)?;
    Ok(object)
}

/// <https://nodejs.org/api/module.html#modulesetsourcemapssupportenabled-options>
pub(crate) fn set_support(
    scope: &Scope<'_>,
    enabled: HandleValue<'_>,
    options: Option<HandleValue<'_>>,
) -> Result<(), Thrown> {
    let enabled = validate_boolean(scope, enabled, "enabled")?;
    let (mut node_modules, mut generated_code) = (false, false);
    if let Some(options) = options.filter(|options| !options.is_undefined()) {
        let options = validate_plain_object(scope, options, "options", false)?;
        let modules_value = options.get_property(scope, c"nodeModules")?;
        let generated_value = options.get_property(scope, c"generatedCode")?;
        if !modules_value.is_undefined() {
            node_modules = validate_boolean(scope, modules_value, "options.nodeModules")?;
        }
        if !generated_value.is_undefined() {
            generated_code = validate_boolean(scope, generated_value, "options.generatedCode")?;
        }
    }
    SUPPORT.set(SourceMapsSupport {
        enabled,
        node_modules,
        generated_code,
    });
    Ok(())
}

/// <https://nodejs.org/api/process.html#processsetsourcemapsenabledval>: also enables or disables
/// the support for `node_modules` and generated code.
pub(crate) fn set_enabled(scope: &Scope<'_>, enabled: HandleValue<'_>) -> Result<(), Thrown> {
    let enabled = validate_boolean(scope, enabled, "enabled")?;
    SUPPORT.set(SourceMapsSupport {
        enabled,
        node_modules: enabled,
        generated_code: enabled,
    });
    Ok(())
}

/// The getter of `process.sourceMapsEnabled`.
pub(crate) fn get_enabled(
    scope: &Scope<'_>,
    _args: js::function::CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    Ok(SUPPORT.get().enabled.to_jsval_throwing(scope)?.get())
}
