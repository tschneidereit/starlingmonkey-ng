// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Stack traces in V8's format, and its stack trace API: <https://v8.dev/docs/stack-trace-api>.
//!
//! The `stack` of an error, of a `DOMException` and of an object `Error.captureStackTrace` was called
//! on starts with the error's name and message when it is first read, and a line follows for each
//! frame. The frames come from SpiderMonkey's stack string.
//!
//! While `Error.prepareStackTrace` is a function, the `stack` is the value that function returns for
//! the error and an array of `CallSite` objects, one per frame.
//!
//! The result replaces the `stack` property, so it is determined once per object, except for a
//! non-extensible one, for which it is on each read. `stack` reads while the result is determined get
//! SpiderMonkey's string.

use std::cell::Cell;

use crate::support::{shared_named_function, this_object, Props};
use js::conversion::{FromJSVal, ToJSVal};
use js::error::ExnThrown;
use js::function::CallbackArgs;
use js::gc::scope::Scope;
use js::native::Value;
use js::prelude::HandleValue;
use js::{Function, Object};
use web_globals::dom_exception::{DOMException, DOMExceptionImpl};

js::instance_local! {
    /// Set while the `stack` of an object is determined.
    static PREPARING: Cell<bool> = const { Cell::new(false) };
}

/// One frame of a stack trace.
#[derive(Default)]
struct Frame {
    /// The function's name, or `None` for top-level code and anonymous functions.
    function: Option<String>,
    /// The script's file name or URL, or `None` for code that `eval` or `Function` compiled.
    file: Option<String>,
    line: u32,
    column: u32,
    is_async: bool,
    /// Where the `eval` or `Function` call that compiled the code is, as V8 describes it, for code
    /// that one compiled.
    eval_origin: Option<String>,
}

/// `text`, a line of SpiderMonkey's stack string, split into the function name and the location
/// at the first `@` that a location starts after: an absolute path, a URL, or a name in `[` or `<`.
/// Without one, the location is a relative path, and the split is at the last `@`. A function
/// name can hold `@`, as a name inferred from the property key `'a@b'` does, and an absolute path
/// can too, as a scoped package's does.
pub(crate) fn split_frame(text: &str) -> Option<(&str, &str)> {
    let starts_location = |rest: &str| {
        rest.starts_with(['/', '[', '<'])
            || rest.split_once(':').is_some_and(|(scheme, _)| {
                scheme.starts_with(|c: char| c.is_ascii_alphabetic())
                    && scheme
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "+.-".contains(c))
            })
    };
    let at = text
        .match_indices('@')
        .map(|(index, _)| index)
        .find(|&index| starts_location(&text[index + 1..]))
        .or_else(|| text.rfind('@'))?;
    Some((&text[..at], &text[at + 1..]))
}

impl Frame {
    /// The frame a line of SpiderMonkey's stack string describes: `[async*]name@file:line:column`,
    /// where `file` is `file line N > eval` for code `eval` compiled.
    fn parse(text: &str) -> Option<Frame> {
        let (name, location) = split_frame(text)?;
        let (name, is_async) = match name.strip_prefix("async*") {
            Some(name) => (name, true),
            None => (name, false),
        };
        let (rest, column) = location.rsplit_once(':')?;
        let (file, line) = rest.rsplit_once(':')?;
        // SpiderMonkey names an anonymous function after the function containing it, followed
        // by `/<`.
        let function = (!name.is_empty() && !name.ends_with('<'))
            .then(|| name.rsplit('/').next().unwrap_or(name).to_string());
        let is_eval = file.ends_with("> eval") || file.ends_with("> Function");
        let (file, eval_origin) = match file.split_once(" line ").filter(|_| is_eval) {
            Some((file, rest)) => {
                let line = rest.split(' ').next().unwrap_or_default();
                (None, Some(format!("eval at <anonymous> ({file}:{line})")))
            }
            None => (Some(file.to_string()), None),
        };
        Some(Frame {
            function,
            file,
            line: line.parse().ok()?,
            column: column.parse().ok()?,
            is_async,
            eval_origin,
        })
    }

    /// V8's text for the frame: `[async ]name (location)`, or `[async ]location` without a name. The
    /// location of code `eval` compiled starts with that of the `eval` call.
    fn describe(&self) -> String {
        let file = self.file.as_deref().unwrap_or("<anonymous>");
        let mut location = format!("{file}:{}:{}", self.line, self.column);
        let mut function = self.function.as_deref();
        if let Some(origin) = &self.eval_origin {
            location = format!("{origin}, {location}");
            function = function.or(Some("eval"));
        }
        let prefix = if self.is_async { "async " } else { "" };
        match function {
            Some(function) => format!("{prefix}{function} ({location})"),
            None => format!("{prefix}{location}"),
        }
    }
}

/// The lines V8 writes for the frames of SpiderMonkey's stack string `stack`, each after a newline.
pub(crate) fn describe_frames(stack: &str) -> String {
    let frames = stack.lines().filter_map(Frame::parse);
    frames.fold(String::new(), |lines, frame| {
        lines + "\n    at " + &frame.describe()
    })
}

/// A frame of a stack trace, as `Error.prepareStackTrace` receives it.
#[core_runtime::jsclass(hidden)]
pub struct CallSite {
    #[no_trace]
    frame: Frame,
}

#[core_runtime::jsmethods]
impl CallSite {
    /// Throws, as V8's does.
    #[constructor]
    fn new(scope: &Scope<'_>) -> Result<Self, ExnThrown> {
        Err(js::error::throw_plain_error(scope, c"Not supported"))
    }

    /// The frame's `this`, which isn't recorded.
    #[method]
    fn get_this(&self) {}

    /// The type of the frame's `this`, which isn't recorded.
    #[method]
    fn get_type_name(&self) -> Option<String> {
        None
    }

    /// The frame's function, which isn't recorded.
    #[method]
    fn get_function(&self) {}

    #[method]
    fn get_function_name(&self) -> Option<String> {
        self.data().frame.function.clone()
    }

    /// The name of the property the frame's function was called through, which isn't recorded.
    #[method]
    fn get_method_name(&self) -> Option<String> {
        None
    }

    #[method]
    fn get_file_name(&self) -> Option<String> {
        self.data().frame.file.clone()
    }

    #[method]
    fn get_script_name_or_source_url(&self) -> Option<String> {
        self.data().frame.file.clone()
    }

    #[method]
    fn get_script_hash(&self) -> String {
        String::new()
    }

    #[method]
    fn get_line_number(&self) -> f64 {
        f64::from(self.data().frame.line)
    }

    #[method]
    fn get_column_number(&self) -> f64 {
        f64::from(self.data().frame.column)
    }

    #[method]
    fn get_enclosing_line_number(&self) -> f64 {
        f64::from(self.data().frame.line)
    }

    #[method]
    fn get_enclosing_column_number(&self) -> f64 {
        f64::from(self.data().frame.column)
    }

    /// The source position, which isn't recorded.
    #[method]
    fn get_position(&self) -> f64 {
        0.0
    }

    #[method]
    fn get_eval_origin(&self) -> Option<String> {
        self.data().frame.eval_origin.clone()
    }

    #[method]
    fn get_promise_index(&self) -> Option<f64> {
        None
    }

    /// Whether the frame's `this` is the global object or `undefined`, which isn't recorded. This
    /// reports it for frames whose function's name isn't a property path such as `obj.method`.
    #[method]
    fn is_toplevel(&self) -> bool {
        !self
            .data()
            .frame
            .function
            .as_deref()
            .unwrap_or("")
            .contains('.')
    }

    #[method]
    fn is_eval(&self) -> bool {
        self.data().frame.eval_origin.is_some()
    }

    #[method]
    fn is_native(&self) -> bool {
        false
    }

    #[method]
    fn is_constructor(&self) -> bool {
        false
    }

    #[method]
    fn is_async(&self) -> bool {
        self.data().frame.is_async
    }

    #[method]
    fn is_promise_all(&self) -> bool {
        false
    }

    #[method(name = "toString")]
    fn describe(&self) -> String {
        self.data().frame.describe()
    }
}

/// Run `f`, whose `stack` reads get SpiderMonkey's strings.
fn with_raw_stacks<T>(f: impl FnOnce() -> T) -> T {
    let previous = PREPARING.replace(true);
    let result = f();
    PREPARING.set(previous);
    result
}

/// `Error.prepareStackTrace`, if it is a function.
fn prepare_function<'s>(
    scope: &'s Scope<'_>,
    error_ctor: Object<'s>,
) -> Result<Option<HandleValue<'s>>, ExnThrown> {
    let prepare = error_ctor.val(scope, c"prepareStackTrace")?;
    Ok(js::function::is_callable(prepare).then_some(prepare))
}

/// The result of `prepare` for `error` and the frames of SpiderMonkey's stack string `stack`.
fn prepare_stack<'s>(
    scope: &'s Scope<'_>,
    error_ctor: Object<'s>,
    prepare: HandleValue<'s>,
    error: Object<'s>,
    stack: &str,
) -> Result<HandleValue<'s>, ExnThrown> {
    let sites = stack
        .lines()
        .filter_map(Frame::parse)
        .map(|frame| {
            js::class::create_instance_with::<CallSiteImpl>(scope, |_| CallSiteImpl { frame })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let sites = js::Array::with_contents(scope, &sites)?;
    let args = [
        error.to_jsval_throwing(scope)?,
        sites.to_jsval_throwing(scope)?,
    ];
    with_raw_stacks(|| Function::call(scope, error_ctor, prepare, &args))
}

/// The realm's `Error` constructor.
pub(crate) fn error_constructor<'s>(scope: &'s Scope<'_>) -> Result<Object<'s>, ExnThrown> {
    crate::support::class_object(scope, js::class_spec::JSProtoKey::JSProto_Error)
}

/// Determine the `stack` of `object` from SpiderMonkey's string `raw`, and make it an own data
/// property if `object` is extensible: the result of `Error.prepareStackTrace` if that is a function,
/// or V8's format otherwise.
fn determine_stack<'s>(
    scope: &'s Scope<'_>,
    object: Object<'s>,
    raw: HandleValue<'s>,
) -> Result<HandleValue<'s>, ExnThrown> {
    if PREPARING.get() || !raw.is_string() {
        return Ok(raw);
    }
    let text = String::from_jsval_throwing(scope, raw, ())?;
    let error_ctor = error_constructor(scope)?;
    let stack = match prepare_function(scope, error_ctor)? {
        Some(prepare) => prepare_stack(scope, error_ctor, prepare, object, &text)?,
        None => {
            let header = with_raw_stacks(|| crate::inspect::stack_header(scope, object))?;
            (header + &describe_frames(&text)).to_jsval_throwing(scope)?
        }
    };
    if object.is_extensible(scope)? {
        object.define_property(scope, c"stack", stack, 0)?;
    }
    Ok(stack)
}

/// `Error.captureStackTrace(object[, constructorOpt])`, whose payload is `original`: call
/// SpiderMonkey's `original`, then replace the `stack` it defined with an accessor that calls
/// [`determine_stack`] when it is read, or with `Error.prepareStackTrace`'s result if that is a
/// function.
fn capture_stack_trace(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    original: HandleValue,
) -> Result<Value, ExnThrown> {
    let args = args.rest(0);
    Function::call(scope, HandleValue::undefined(), original, &args)?;
    let Some(object) = args
        .first()
        .and_then(|target| Object::from_value(scope, *target).ok())
    else {
        return Ok(js::value::undefined());
    };
    let raw = object.val(scope, c"stack")?;
    if prepare_function(scope, error_constructor(scope)?)?.is_some() {
        determine_stack(scope, object, raw)?;
        return Ok(js::value::undefined());
    }
    let captured = js::Array::with_contents(scope, &[object.to_jsval_throwing(scope)?, raw])?;
    let getter = Function::new_callback(scope, c"stack", 0, captured_stack_getter, *captured)?;
    let setter = shared_named_function(scope, stack_setter, c"stack", 1)?;
    object.define_accessor(scope, c"stack", Some(*getter), Some(setter), 0)?;
    Ok(js::value::undefined())
}

/// The `stack` getter of an object `Error.captureStackTrace` was called on, whose payload is an array
/// of the object and SpiderMonkey's string.
fn captured_stack_getter(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    captured: HandleValue,
) -> Result<Value, ExnThrown> {
    let captured = Object::from_jsval_throwing(scope, captured, ())?;
    let object = Object::from_jsval_throwing(scope, captured.get_element(scope, 0)?, ())?;
    let raw = captured.get_element(scope, 1)?;
    Ok(determine_stack(scope, object, raw)?.get())
}

/// The `stack` setter: define an own data property of the receiver.
fn stack_setter(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let this = this_object(scope, &args)?;
    this.define_property(scope, c"stack", args.get(0), 0)?;
    Ok(js::value::undefined())
}

/// The first error object or `DOMException` in the prototype chain of `value`, which starts with
/// `value` itself. SpiderMonkey's `stack` getter returns the stack of the same object.
/// `Error.prototype` and the prototypes of the other error classes aren't error objects.
fn error_in_chain<'s>(
    scope: &'s Scope<'_>,
    value: HandleValue<'s>,
) -> Result<Option<Object<'s>>, ExnThrown> {
    let mut current = Object::from_value(scope, value).ok();
    while let Some(object) = current {
        if js::exception::is_error_object(scope, object.to_jsval_throwing(scope)?)
            || object.cast::<DOMException>().is_ok()
        {
            return Ok(Some(object));
        }
        current = object.get_prototype(scope)?;
    }
    Ok(None)
}

/// The `stack` getter of `Error.prototype` and `DOMException.prototype`, whose payload is the
/// engine's getter `original`: the `stack` that [`determine_stack`] returns for the error.
fn stack_getter(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    original: HandleValue,
) -> Result<Value, ExnThrown> {
    let this = scope.root_value(args.this());
    let raw = Function::call(scope, this, original, js::function::EmptyArgs)?;
    match error_in_chain(scope, this)? {
        Some(error) => Ok(determine_stack(scope, error, raw)?.get()),
        None => Ok(raw.get()),
    }
}

/// Make `Error.captureStackTrace` and the `stack` of the errors and `DOMException`s of the current
/// realm behave as in V8.
pub(crate) fn install(scope: &Scope<'_>) -> Result<(), ExnThrown> {
    let error_ctor = error_constructor(scope)?;
    let capture = error_ctor.val(scope, c"captureStackTrace")?;
    if js::function::is_callable(capture) {
        let wrapper =
            Function::new_callback(scope, c"captureStackTrace", 2, capture_stack_trace, capture)?;
        error_ctor.define_property(scope, c"captureStackTrace", *wrapper, 0)?;
    }
    let error_prototype =
        js::class::get_class_prototype(scope, js::class_spec::JSProtoKey::JSProto_Error)?;
    if let Some(prototype) = Object::from_handle(error_prototype) {
        wrap_stack_accessor(scope, prototype)?;
    }
    if let Some(prototype) = js::class::get_prototype_object_for::<DOMExceptionImpl>(scope) {
        wrap_stack_accessor(scope, prototype)?;
    }
    Ok(())
}

/// Replace the getter and setter of `prototype`'s `stack` with [`stack_getter`] and
/// [`stack_setter`].
fn wrap_stack_accessor(scope: &Scope<'_>, prototype: Object<'_>) -> Result<(), ExnThrown> {
    let stack = js::class::get_or_init_property_id(scope, c"stack")?;
    let Some(property) = prototype.own_property_descriptor(scope, stack)? else {
        return Ok(());
    };
    let Some(getter) = property.getter.filter(|getter| getter.is_callable()) else {
        return Ok(());
    };
    let getter = Function::new_callback(scope, c"stack", 0, stack_getter, getter)?;
    let setter = shared_named_function(scope, stack_setter, c"stack", 1)?;
    prototype.define_accessor(scope, c"stack", Some(*getter), Some(setter), 0)
}
