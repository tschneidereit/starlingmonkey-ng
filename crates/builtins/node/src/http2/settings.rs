// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The settings objects of `node:http2`, ported from Node.js's `lib/internal/http2/util.js` and
//! `core.js`.

use js::conversion::{FromJSVal, ToJSVal};
use js::error::ExnThrown;
use js::gc::scope::Scope;
use js::prelude::HandleValue;
use js::Object;

use super::engine::{setting, Settings};
use super::headers::object_or_undefined;
use crate::errors::{ErrorKind, NodeError, Thrown};
use crate::support::to_int32;

/// The number of custom settings a session can have.
const MAX_CUSTOM_SETTINGS: usize = 10;

/// The largest value of a setting.
const MAX_VALUE: f64 = 4294967295.0;

/// `ERR_HTTP2_TOO_MANY_CUSTOM_SETTINGS`.
pub(super) fn too_many_custom_settings() -> NodeError {
    NodeError::new(
        ErrorKind::Error,
        "ERR_HTTP2_TOO_MANY_CUSTOM_SETTINGS",
        "Number of custom settings exceeds MAX_ADDITIONAL_SETTINGS",
    )
}

/// `ERR_HTTP2_INVALID_SETTING_VALUE` for the setting `name` with `value`, which has to be in
/// `range`, or a boolean if that is `None`.
fn invalid_value(
    scope: &Scope<'_>,
    name: &str,
    value: HandleValue<'_>,
    range: Option<(f64, f64)>,
) -> Result<Thrown, ExnThrown> {
    let text = crate::errors::js_string(scope, value)?;
    let kind = match range {
        Some(_) => ErrorKind::RangeError,
        None => ErrorKind::TypeError,
    };
    let error = NodeError::new(
        kind,
        "ERR_HTTP2_INVALID_SETTING_VALUE",
        format!("Invalid value for setting \"{name}\": {text}"),
    )
    .to_value(scope)?;
    let object = Object::from_jsval_throwing(scope, error, ())?;
    object.set_property(scope, c"actual", value)?;
    if let Some((min, max)) = range {
        object.set_property(scope, c"min", min)?;
        object.set_property(scope, c"max", max)?;
    }
    Ok(js::exception::throw_value(scope, error).into())
}

/// Check that `value` is `undefined` or a number in `range`.
fn validate_range(
    scope: &Scope<'_>,
    name: &str,
    value: HandleValue<'_>,
    range: (f64, f64),
) -> Result<(), Thrown> {
    let valid = value.is_undefined()
        || value.is_number() && !(value.to_number() < range.0 || value.to_number() > range.1);
    if valid {
        Ok(())
    } else {
        Err(invalid_value(scope, name, value, Some(range))?)
    }
}

/// The numbers of the string keys of `object`, as `Number(key)` converts them, with their values.
fn numbered_entries<'s>(
    scope: &'s Scope<'_>,
    object: Object<'_>,
) -> Result<Vec<(HandleValue<'s>, HandleValue<'s>)>, ExnThrown> {
    let mut entries = Vec::new();
    for key in object.own_enumerable_keys(scope)? {
        let id = scope.root_id(js::id::value_to_id(scope, key)?);
        let value = object.get_property_by_id(scope, id)?;
        let number = f64::from_jsval_throwing(scope, key, ())?;
        entries.push((scope.root_value(js::value::from_f64(number)), value));
    }
    Ok(entries)
}

/// Check `settings` as Node.js's `validateSettings` does.
pub(super) fn validate(scope: &Scope<'_>, settings: Object<'_>) -> Result<(), Thrown> {
    let custom = settings.get_property(scope, c"customSettings")?;
    let custom = object_or_undefined(scope, custom, "customSettings", "an instance of Number")?;
    if let Some(custom) = custom {
        let entries = numbered_entries(scope, custom)?;
        if entries.len() > MAX_CUSTOM_SETTINGS {
            return Err(too_many_custom_settings().into());
        }
        for (id, value) in entries {
            validate_range(scope, "customSettings:id", id, (0.0, 65535.0))?;
            let number = f64::from_jsval_throwing(scope, value, ())?;
            let number = scope.root_value(js::value::from_f64(number));
            validate_range(scope, "customSettings:value", number, (0.0, MAX_VALUE))?;
        }
    }
    for (name, label, range) in [
        (c"headerTableSize", "headerTableSize", (0.0, MAX_VALUE)),
        (
            c"initialWindowSize",
            "initialWindowSize",
            (0.0, 2147483647.0),
        ),
        (c"maxFrameSize", "maxFrameSize", (16384.0, 16777215.0)),
        (
            c"maxConcurrentStreams",
            "maxConcurrentStreams",
            (0.0, MAX_VALUE),
        ),
        (c"maxHeaderListSize", "maxHeaderListSize", (0.0, MAX_VALUE)),
        (c"maxHeaderSize", "maxHeaderSize", (0.0, MAX_VALUE)),
    ] {
        validate_range(scope, label, settings.get_property(scope, name)?, range)?;
    }
    for (name, label) in [
        (c"enablePush", "enablePush"),
        (c"enableConnectProtocol", "enableConnectProtocol"),
    ] {
        let value = settings.get_property(scope, name)?;
        if !value.is_undefined() && !value.is_boolean() {
            return Err(invalid_value(scope, label, value, None)?);
        }
    }
    Ok(())
}

/// The setting that a custom setting with the ID `id` sets in Node.js, whose
/// `updateSettingsBuffer` takes the IDs 1 to 6 for the positions of its settings.
fn known_setting(id: u16) -> Option<u16> {
    Some(match id {
        1 => setting::ENABLE_PUSH,
        2 => setting::INITIAL_WINDOW_SIZE,
        3 => setting::MAX_FRAME_SIZE,
        4 => setting::MAX_CONCURRENT_STREAMS,
        5 => setting::MAX_HEADER_LIST_SIZE,
        6 => setting::ENABLE_CONNECT_PROTOCOL,
        _ => return None,
    })
}

/// The entries of a `SETTINGS` frame with `settings`, as Node.js's `updateSettingsBuffer` reads
/// them, in the order Node.js sends them.
pub(super) fn entries(scope: &Scope<'_>, settings: Object<'_>) -> Result<Vec<(u16, u32)>, Thrown> {
    let mut known: [Option<u32>; 9] = [None; 9];
    let mut custom: Vec<(u16, u32)> = Vec::new();
    let given = settings.get_property(scope, c"customSettings")?;
    if let Ok(given) = Object::from_value(scope, given) {
        for (key, value) in numbered_entries(scope, given)? {
            if !value.is_number() {
                continue;
            }
            let id = key.to_number();
            if !(id > 0.0 && id <= 65535.0) {
                return Err(invalid_value(
                    scope,
                    "Range Error",
                    key,
                    Some((0.0, 65535.0)),
                )?);
            }
            let number = value.to_number();
            if !(number > 0.0 && number <= MAX_VALUE) {
                return Err(invalid_value(
                    scope,
                    "Range Error",
                    value,
                    Some((0.0, MAX_VALUE)),
                )?);
            }
            let (id, number) = (id as u16, number as u32);
            if let Some(id) = known_setting(id) {
                known[usize::from(id)] = Some(number);
            } else if let Some(entry) = custom.iter_mut().find(|(known, _)| *known == id) {
                entry.1 = number;
            } else if custom.len() == MAX_CUSTOM_SETTINGS {
                return Err(too_many_custom_settings().into());
            } else {
                custom.push((id, number));
            }
        }
    }
    for (id, name) in [
        (setting::HEADER_TABLE_SIZE, c"headerTableSize"),
        (setting::MAX_CONCURRENT_STREAMS, c"maxConcurrentStreams"),
        (setting::INITIAL_WINDOW_SIZE, c"initialWindowSize"),
        (setting::MAX_FRAME_SIZE, c"maxFrameSize"),
    ] {
        let value = settings.get_property(scope, name)?;
        if value.is_number() {
            known[usize::from(id)] = Some(to_int32(value.to_number()) as u32);
        }
    }
    let list_size = settings.get_property(scope, c"maxHeaderListSize")?;
    let size = settings.get_property(scope, c"maxHeaderSize")?;
    if list_size.is_number() || size.is_number() {
        let mut value = list_size;
        if !size.is_undefined() && !js::comparison::strictly_equal(scope, size, list_size)? {
            let message = "settings.maxHeaderSize overwrite settings.maxHeaderListSize";
            crate::process::emit_warning(scope, message, "Warning")?;
            value = size;
        }
        let value = crate::support::number_or(value, 0.0);
        known[usize::from(setting::MAX_HEADER_LIST_SIZE)] = Some(to_int32(value) as u32);
    }
    for (id, name) in [
        (setting::ENABLE_PUSH, c"enablePush"),
        (setting::ENABLE_CONNECT_PROTOCOL, c"enableConnectProtocol"),
    ] {
        let value = settings.get_property(scope, name)?;
        if value.is_boolean() {
            known[usize::from(id)] = Some(u32::from(value.to_boolean()));
        }
    }
    let mut entries: Vec<(u16, u32)> = known
        .into_iter()
        .enumerate()
        .filter_map(|(id, value)| Some((id as u16, value?)))
        .collect();
    entries.extend(custom);
    Ok(entries)
}

/// The IDs of the `remoteCustomSettings` option `value`, an array, or `undefined` for none.
pub(super) fn remote_custom_settings(
    scope: &Scope<'_>,
    value: HandleValue<'_>,
) -> Result<Vec<u16>, Thrown> {
    let mut ids = Vec::new();
    for id in crate::support::array_elements(scope, value)?.unwrap_or_default() {
        if !id.is_number() || !(0.0..=65535.0).contains(&id.to_number()) {
            return Err(invalid_value(
                scope,
                "Range Error",
                id,
                Some((0.0, 65535.0)),
            )?);
        }
        ids.push(id.to_number() as u16);
    }
    Ok(ids)
}

/// Check the `remoteCustomSettings` option of `options`: `undefined`, or an array that isn't too
/// long.
pub(super) fn validate_remote_custom_settings(
    scope: &Scope<'_>,
    options: Object<'_>,
) -> Result<(), Thrown> {
    let value = options.get_property(scope, c"remoteCustomSettings")?;
    if value.is_undefined() {
        return Ok(());
    }
    let Some(ids) = crate::support::array_elements(scope, value)? else {
        let name = "options.remoteCustomSettings";
        return Err(NodeError::invalid_arg_type(scope, name, "an instance of Array", value).into());
    };
    if ids.len() > MAX_CUSTOM_SETTINGS {
        return Err(too_many_custom_settings().into());
    }
    Ok(())
}

/// `settings` as an object that inherits from `Object.prototype`, or from nothing for the default
/// settings.
pub(super) fn to_object<'s>(
    scope: &'s Scope<'_>,
    settings: &Settings,
    default: bool,
) -> Result<Object<'s>, ExnThrown> {
    let object = if default {
        Object::new_with_null_prototype(scope)?
    } else {
        Object::new_plain(scope)?
    };
    object.set_property(scope, c"headerTableSize", settings.header_table_size)?;
    object.set_property(scope, c"enablePush", settings.enable_push)?;
    object.set_property(scope, c"initialWindowSize", settings.initial_window_size)?;
    object.set_property(scope, c"maxFrameSize", settings.max_frame_size)?;
    object.set_property(
        scope,
        c"maxConcurrentStreams",
        settings.max_concurrent_streams,
    )?;
    let names = if default {
        [c"maxHeaderSize", c"maxHeaderListSize"]
    } else {
        [c"maxHeaderListSize", c"maxHeaderSize"]
    };
    for name in names {
        object.set_property(scope, name, settings.max_header_list_size)?;
    }
    object.set_property(
        scope,
        c"enableConnectProtocol",
        settings.enable_connect_protocol,
    )?;
    if !settings.custom.is_empty() {
        let custom = Object::new_plain(scope)?;
        for &(id, value) in &settings.custom {
            custom.set_element(scope, u32::from(id), value)?;
        }
        object.set_property(scope, c"customSettings", custom)?;
    }
    Ok(object)
}

/// `http2.getPackedSettings(settings)`: the payload of a `SETTINGS` frame with `settings`.
pub(super) fn pack<'s>(
    scope: &'s Scope<'_>,
    settings: HandleValue<'_>,
) -> Result<HandleValue<'s>, Thrown> {
    let mut packed = Vec::new();
    let settings = object_or_undefined(scope, settings, "settings", "of type object")?;
    if let Some(settings) = settings {
        validate(scope, settings)?;
        for (id, value) in entries(scope, settings)? {
            packed.extend_from_slice(&id.to_be_bytes());
            packed.extend_from_slice(&value.to_be_bytes());
        }
    }
    Ok(crate::buffer::buffer_from_vec(scope, packed)?.to_jsval_throwing(scope)?)
}

/// `http2.getUnpackedSettings(buffer, options)`: the settings in `buffer`, the payload of a
/// `SETTINGS` frame, which are checked if `options.validate` is truthy.
pub(super) fn unpack<'s>(
    scope: &'s Scope<'_>,
    buffer: HandleValue<'_>,
    options: Option<HandleValue<'_>>,
) -> Result<Object<'s>, Thrown> {
    let view = js::ArrayBufferView::from_value(scope, buffer)
        .filter(|view| view.view_kind().is_typed_array());
    let Some(view) = view else {
        let expected = "an instance of Buffer or TypedArray";
        return Err(NodeError::invalid_arg_type(scope, "buf", expected, buffer).into());
    };
    // Node.js reads the elements of the array as bytes.
    let bytes = if view.view_kind().element_size() == 1 {
        view.copy_bytes(scope)?
    } else {
        crate::support::list_from_array_like(scope, buffer)?
            .into_iter()
            .map(|element| crate::support::number_or(element, 0.0) as u8)
            .collect()
    };
    if bytes.len() % 6 != 0 {
        return Err(NodeError::new(
            ErrorKind::RangeError,
            "ERR_HTTP2_INVALID_PACKED_SETTINGS_LENGTH",
            "Packed settings length must be a multiple of six",
        )
        .into());
    }
    let settings = Object::new_plain(scope)?;
    for entry in bytes.as_chunks::<6>().0 {
        let id = u16::from_be_bytes([entry[0], entry[1]]);
        let value = u32::from_be_bytes([entry[2], entry[3], entry[4], entry[5]]);
        match id {
            setting::HEADER_TABLE_SIZE => {
                settings.set_property(scope, c"headerTableSize", value)?
            }
            setting::ENABLE_PUSH => settings.set_property(scope, c"enablePush", value != 0)?,
            setting::MAX_CONCURRENT_STREAMS => {
                settings.set_property(scope, c"maxConcurrentStreams", value)?
            }
            setting::INITIAL_WINDOW_SIZE => {
                settings.set_property(scope, c"initialWindowSize", value)?
            }
            setting::MAX_FRAME_SIZE => settings.set_property(scope, c"maxFrameSize", value)?,
            setting::MAX_HEADER_LIST_SIZE => {
                settings.set_property(scope, c"maxHeaderSize", value)?;
                settings.set_property(scope, c"maxHeaderListSize", value)?;
            }
            setting::ENABLE_CONNECT_PROTOCOL => {
                settings.set_property(scope, c"enableConnectProtocol", value != 0)?
            }
            _ => {
                let existing = settings.get_property(scope, c"customSettings")?;
                let custom = match Object::from_value(scope, existing) {
                    Ok(custom) => custom,
                    Err(_) => {
                        let custom = Object::new_plain(scope)?;
                        settings.set_property(scope, c"customSettings", custom)?;
                        custom
                    }
                };
                custom.set_element(scope, u32::from(id), value)?;
            }
        }
    }
    let validates = match options {
        Some(options) => match Object::from_value(scope, options) {
            Ok(options) => crate::support::truthy(scope, options, c"validate")?,
            Err(_) => false,
        },
        None => false,
    };
    if validates {
        validate(scope, settings)?;
    }
    Ok(settings)
}
