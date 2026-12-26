// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! `util.MIMEType` and `util.MIMEParams`, which follow Node.js's `lib/internal/mime.js`. See
//! <https://nodejs.org/api/util.html#class-utilmimetype>.

use js::conversion::{FromJSVal, ToJSVal};
use js::error::ExnThrown;
use js::gc::handle::Heap;
use js::gc::scope::Scope;
use js::prelude::HandleValue;
use js::Object;

use crate::errors::{ErrorKind, NodeError, Thrown};

/// Whether `c` is HTTP whitespace.
fn is_whitespace(c: char) -> bool {
    matches!(c, '\r' | '\n' | '\t' | ' ')
}

/// Whether `c` is an HTTP token code point.
fn is_token(c: char) -> bool {
    c.is_ascii_alphanumeric() || "!#$%&'*+-.^_`|~".contains(c)
}

/// Whether `c` is an HTTP quoted-string token code point.
fn is_quoted_string(c: char) -> bool {
    matches!(c, '\t' | ' '..='~' | '\u{80}'..='\u{ff}')
}

/// `ERR_INVALID_MIME_SYNTAX` for `production` in `text`, whose character at the UTF-16 offset
/// `index` is invalid, if given.
fn invalid_syntax(production: &str, text: &str, index: Option<usize>) -> NodeError {
    let at = index.map_or_else(String::new, |index| format!(" at {index}"));
    NodeError::new(
        ErrorKind::TypeError,
        "ERR_INVALID_MIME_SYNTAX",
        format!("The MIME syntax for a {production} in \"{text}\" is invalid{at}"),
    )
}

/// The UTF-16 offset of the first character of `text` that isn't `valid`.
fn first_invalid(text: &str, valid: fn(char) -> bool) -> Option<usize> {
    let index = text.find(|c| !valid(c))?;
    Some(text[..index].encode_utf16().count())
}

/// Check that `text`, the `production` of the MIME type `source`, isn't empty and only has token
/// characters. Returns it in lower case.
fn check_token(production: &str, text: &str, source: &str) -> Result<String, NodeError> {
    let invalid = first_invalid(text, is_token);
    if text.is_empty() || invalid.is_some() {
        return Err(invalid_syntax(production, source, invalid));
    }
    Ok(text.to_ascii_lowercase())
}

/// Node.js's `parseTypeAndSubtype`: the type and subtype of the MIME type `source`, and what
/// follows the `;` after them.
fn parse_type_and_subtype(source: &str) -> Result<(String, String, &str), NodeError> {
    let text = source.trim_start_matches(is_whitespace);
    let Some((name, rest)) = text.split_once('/') else {
        return Err(invalid_syntax(
            "type",
            source,
            first_invalid(text, is_token),
        ));
    };
    let name = check_token("type", name, source)?;
    let (subtype, params) = rest.split_once(';').unwrap_or((rest, ""));
    let subtype = subtype.trim_end_matches(is_whitespace);
    let subtype = check_token("subtype", subtype, source)?;
    Ok((name, subtype, params))
}

/// The value of the quoted string whose opening quote was before `text`, without its escapes, and
/// what follows its closing quote. The end of `text` closes the string too. A `\` at the end of
/// `text` stands for itself.
fn parse_quoted(text: &str) -> (String, &str) {
    let mut value = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => break,
            '\\' => value.push(chars.next().unwrap_or('\\')),
            c => value.push(c),
        }
    }
    (value, chars.as_str())
}

/// Node.js's `MIMEParams.prototype.#parse`: add the parameters in `source` to `params`. Parameters
/// without a value, with an invalid name or value, or whose name came before are skipped.
fn parse_params(scope: &Scope<'_>, source: &str, params: js::Map<'_>) -> Result<(), ExnThrown> {
    let mut rest = source.trim_end_matches(is_whitespace);
    while !rest.is_empty() {
        rest = rest.trim_start_matches(is_whitespace);
        let end = rest.find([';', '=']).unwrap_or(rest.len());
        let (name, after) = rest.split_at(end);
        let name = name.to_ascii_lowercase();
        let mut after = after.chars();
        let delimiter = after.next();
        rest = after.as_str();
        if delimiter == Some(';') {
            continue;
        }
        if rest.is_empty() {
            break;
        }
        let value = if let Some(quoted) = rest.strip_prefix('"') {
            let (value, after) = parse_quoted(quoted);
            rest = after;
            value
        } else {
            let end = rest.find(';').unwrap_or(rest.len());
            let (value, after) = rest.split_at(end);
            rest = after;
            let value = value.trim_end_matches(is_whitespace);
            if value.is_empty() {
                continue;
            }
            value.to_string()
        };
        if !name.is_empty() && name.chars().all(is_token) && value.chars().all(is_quoted_string) {
            let scope = scope.inner_scope();
            let name = name.as_str().to_jsval_throwing(&scope)?;
            if !params.has(&scope, name)? {
                params.insert(&scope, name, value.as_str().to_jsval_throwing(&scope)?)?;
            }
        }
        // Skip the UTF-16 unit after the value. Half of a surrogate pair is left of a character
        // with two, which makes the next name invalid, as the whole character does.
        let mut after = rest.chars();
        if after.next().is_some_and(|c| c.len_utf16() == 1) {
            rest = after.as_str();
        }
    }
    Ok(())
}

/// The parameters in `params` as a MIME type lists them, with values that aren't tokens quoted.
fn serialize_params(scope: &Scope<'_>, params: js::Map<'_>) -> Result<String, ExnThrown> {
    let mut text = String::new();
    for (name, value) in params.entries_vec(scope)? {
        let name = String::from_jsval_throwing(scope, name, ())?;
        let value = String::from_jsval_throwing(scope, value, ())?;
        if !text.is_empty() {
            text.push(';');
        }
        text.push_str(&name);
        text.push('=');
        if !value.is_empty() && value.chars().all(is_token) {
            text.push_str(&value);
            continue;
        }
        text.push('"');
        for c in value.chars() {
            if matches!(c, '"' | '\\') {
                text.push('\\');
            }
            text.push(c);
        }
        text.push('"');
    }
    Ok(text)
}

/// `name` converted to a string in lower case, the key of a parameter.
fn param_key<'s>(
    scope: &'s Scope<'_>,
    name: Option<HandleValue<'_>>,
) -> Result<HandleValue<'s>, ExnThrown> {
    let name = string_arg(scope, name)?.to_ascii_lowercase();
    name.as_str().to_jsval_throwing(scope)
}

/// An argument converted to a string, `undefined` if it is missing.
fn string_arg(scope: &Scope<'_>, value: Option<HandleValue<'_>>) -> Result<String, ExnThrown> {
    String::from_jsval_throwing(scope, value.unwrap_or(HandleValue::undefined()), ())
}

/// <https://nodejs.org/api/util.html#class-utilmimeparams>
#[core_runtime::jsclass(
    name = "MIMEParams",
    hidden,
    invalid_this = "crate::errors::invalid_this"
)]
pub struct MimeParams {
    /// The values by lower-case name.
    params: Heap<js::collections::map::Map>,
}

#[core_runtime::jsmethods(node_args)]
impl MimeParams {
    #[constructor]
    fn new(&self, scope: &Scope<'_>) -> Result<(), ExnThrown> {
        self.data().params.set(js::Map::new(scope)?);
        Ok(())
    }

    /// <https://nodejs.org/api/util.html#mimeparamsdeletename>
    #[method(length = 1)]
    fn delete(&self, scope: &Scope<'_>, name: Option<HandleValue<'_>>) -> Result<(), ExnThrown> {
        let key = param_key(scope, name)?;
        self.data().params.get(scope).delete(scope, key)?;
        Ok(())
    }

    /// <https://nodejs.org/api/util.html#mimeparamsgetname>
    #[method(length = 1)]
    fn get<'r>(
        &self,
        scope: &'r Scope<'_>,
        name: Option<HandleValue<'_>>,
    ) -> Result<HandleValue<'r>, ExnThrown> {
        let key = param_key(scope, name)?;
        let value = self.data().params.get(scope).lookup(scope, key)?;
        Ok(if value.is_undefined() {
            HandleValue::null()
        } else {
            value
        })
    }

    /// <https://nodejs.org/api/util.html#mimeparamshasname>
    #[method(length = 1)]
    fn has(&self, scope: &Scope<'_>, name: Option<HandleValue<'_>>) -> Result<bool, ExnThrown> {
        let key = param_key(scope, name)?;
        self.data().params.get(scope).has(scope, key)
    }

    /// <https://nodejs.org/api/util.html#mimeparamssetname-value>
    #[method(length = 2)]
    fn set(
        &self,
        scope: &Scope<'_>,
        name: Option<HandleValue<'_>>,
        value: Option<HandleValue<'_>>,
    ) -> Result<(), Thrown> {
        let name = string_arg(scope, name)?.to_ascii_lowercase();
        let value = string_arg(scope, value)?;
        check_token("parameter name", &name, &name)?;
        if let Some(index) = first_invalid(&value, is_quoted_string) {
            return Err(invalid_syntax("parameter value", &value, Some(index)).into());
        }
        let name = name.as_str().to_jsval_throwing(scope)?;
        let value = value.as_str().to_jsval_throwing(scope)?;
        self.data().params.get(scope).insert(scope, name, value)?;
        Ok(())
    }

    /// <https://nodejs.org/api/util.html#mimeparamsentries>: a `Map` iterator, where Node.js
    /// returns a generator.
    #[method]
    fn entries<'r>(&self, scope: &'r Scope<'_>) -> Result<HandleValue<'r>, ExnThrown> {
        self.data().params.get(scope).entries(scope)
    }

    /// <https://nodejs.org/api/util.html#mimeparamskeys>: a `Map` iterator, where Node.js returns
    /// a generator.
    #[method]
    fn keys<'r>(&self, scope: &'r Scope<'_>) -> Result<HandleValue<'r>, ExnThrown> {
        self.data().params.get(scope).keys(scope)
    }

    /// <https://nodejs.org/api/util.html#mimeparamsvalues>: a `Map` iterator, where Node.js
    /// returns a generator.
    #[method]
    fn values<'r>(&self, scope: &'r Scope<'_>) -> Result<HandleValue<'r>, ExnThrown> {
        self.data().params.get(scope).values(scope)
    }

    /// The parameters as a MIME type lists them.
    #[allow(clippy::wrong_self_convention)]
    #[method]
    fn to_string(&self, scope: &Scope<'_>) -> Result<String, ExnThrown> {
        serialize_params(scope, self.data().params.get(scope))
    }
}

/// <https://nodejs.org/api/util.html#class-utilmimetype>
#[core_runtime::jsclass(
    name = "MIMEType",
    hidden,
    invalid_this = "crate::errors::invalid_this"
)]
pub struct MimeType {
    #[no_trace]
    type_name: String,
    #[no_trace]
    subtype: String,
    params: Heap<MimeParamsImpl>,
}

impl MimeTypeImpl {
    /// The type and subtype, separated by a `/`.
    fn essence(&self) -> String {
        format!("{}/{}", self.type_name, self.subtype)
    }
}

/// A new `MIMEParams` with the parameters in `source`.
fn new_params<'s>(scope: &'s Scope<'_>, source: &str) -> Result<MimeParams<'s>, ExnThrown> {
    let params = js::Map::new(scope)?;
    parse_params(scope, source, params)?;
    js::class::create_instance_with::<MimeParamsImpl>(scope, |_| MimeParamsImpl {
        params: Heap::from(params),
    })
}

#[core_runtime::jsmethods(node_args)]
impl MimeType {
    /// <https://nodejs.org/api/util.html#new-mimetypeinput>
    #[constructor(length = 1)]
    fn new(
        &self,
        scope: &Scope<'_>,
        input: Option<HandleValue<'_>>,
        no_throw: Option<HandleValue<'_>>,
    ) -> Result<(), Thrown> {
        let input = string_arg(scope, input)?;
        if no_throw.is_some_and(|no_throw| !no_throw.is_null_or_undefined()) {
            return Err(NodeError::illegal_constructor().into());
        }
        let (type_name, subtype, params) = parse_type_and_subtype(&input)?;
        let params = new_params(scope, params)?;
        let mut data = self.data_mut();
        data.type_name = type_name;
        data.subtype = subtype;
        data.params.set(params);
        Ok(())
    }

    /// `MIMEType.parse(input)`: the `MIMEType` of `input`, or `null` if it is invalid.
    #[static_method(length = 1)]
    fn parse<'s>(
        scope: &'s Scope<'_>,
        input: Option<HandleValue<'_>>,
    ) -> Result<HandleValue<'s>, ExnThrown> {
        let input = string_arg(scope, input)?;
        let Ok((type_name, subtype, params)) = parse_type_and_subtype(&input) else {
            return Ok(HandleValue::null());
        };
        let params = new_params(scope, params)?;
        js::class::create_instance_with::<MimeTypeImpl>(scope, |_| MimeTypeImpl {
            type_name,
            subtype,
            params: Heap::from(params),
        })?
        .to_jsval_throwing(scope)
    }

    /// <https://nodejs.org/api/util.html#mimetypetype>
    #[getter(name = "type")]
    fn type_name(&self) -> String {
        self.data().type_name.clone()
    }

    #[setter(name = "type")]
    fn set_type_name(&self, scope: &Scope<'_>, value: HandleValue<'_>) -> Result<(), Thrown> {
        let value = String::from_jsval_throwing(scope, value, ())?;
        self.data_mut().type_name = check_token("type", &value, &value)?;
        Ok(())
    }

    /// <https://nodejs.org/api/util.html#mimetypesubtype>
    #[getter]
    fn subtype(&self) -> String {
        self.data().subtype.clone()
    }

    #[setter(name = "subtype")]
    fn set_subtype(&self, scope: &Scope<'_>, value: HandleValue<'_>) -> Result<(), Thrown> {
        let value = String::from_jsval_throwing(scope, value, ())?;
        self.data_mut().subtype = check_token("subtype", &value, &value)?;
        Ok(())
    }

    /// <https://nodejs.org/api/util.html#mimetypeessence>
    #[getter]
    fn essence(&self) -> String {
        self.data().essence()
    }

    /// <https://nodejs.org/api/util.html#mimetypeparams>
    #[getter]
    fn params<'r>(&self, scope: &'r Scope<'_>) -> MimeParams<'r> {
        self.data().params.get(scope)
    }

    /// <https://nodejs.org/api/util.html#mimetypetostring>
    #[allow(clippy::wrong_self_convention)]
    #[method]
    fn to_string(&self, scope: &Scope<'_>) -> Result<String, ExnThrown> {
        let params = self.data().params.get(scope);
        let params = params.data().params.get(scope);
        let params = serialize_params(scope, params)?;
        let essence = self.data().essence();
        Ok(if params.is_empty() {
            essence
        } else {
            format!("{essence};{params}")
        })
    }
}

/// Register the classes for `global`, with the prototypes' aliases: `toJSON` is `toString`, and
/// `MIMEParams.prototype[Symbol.iterator]` is `entries`.
pub(crate) fn register_classes(scope: &Scope<'_>, global: Object<'_>) -> Result<(), ExnThrown> {
    MimeParams::add_to_global(scope, global);
    MimeType::add_to_global(scope, global);
    let params = js::class::get_prototype_object_for::<MimeParamsImpl>(scope).ok_or(ExnThrown)?;
    let types = js::class::get_prototype_object_for::<MimeTypeImpl>(scope).ok_or(ExnThrown)?;
    for proto in [params, types] {
        let to_string = proto.get_property(scope, c"toString")?;
        proto.define_property(scope, c"toJSON", to_string, 0)?;
    }
    let entries = params.get_property(scope, c"entries")?;
    let iterator = js::symbol::get_well_known_key(scope, js::native::SymbolCode::iterator);
    params.define_value_by_id(scope, scope.root_id(iterator), entries, 0)
}
