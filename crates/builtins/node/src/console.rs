// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! `Console` and the methods of the `console` global under `--node-compat`. See
//! <https://nodejs.org/api/console.html>.
//!
//! The methods follow Node.js's `lib/internal/console/constructor.js`. Colors are not supported.
//! The global console writes to `process.stdout` and `process.stderr`. Until the program replaces
//! one of them or its `write`, the text goes to the runtime's own console method instead, which
//! prints it or passes it to a debugger.

use std::borrow::Cow;
use std::collections::HashMap;
use std::ffi::CStr;

use js::conversion::{to_boolean, FromJSVal, ToJSVal};
use js::error::{ExnThrown, OutOfMemory, ThrowException};
use js::function::CallbackArgs;
use js::gc::handle::Heap;
use js::gc::scope::Scope;
use js::native::{SymbolCode, Value};
use js::object::ESClass;
use js::prelude::HandleValue;
use js::{Function, Object};

use crate::diagnostics_channel::{publish_value, Topic};
use crate::errors::{validate_integer, validate_plain_object, ErrorKind, NodeError, Thrown};
use crate::inspect::InspectOptions;
use crate::process::global_process;
use crate::support::{has_method, is_str, list_from_array_like, nop, Props};

/// The realm object marker of the `console` object [`install`] sets up.
struct GlobalConsole;

/// The `console` object [`install`] set up, even if the global's `console` property was
/// reassigned since.
pub(crate) fn console_object<'s>(scope: &'s Scope<'_>) -> Option<Object<'s>> {
    js::class::realm_object::<GlobalConsole>(scope)
}

/// The methods that write a message.
#[derive(Clone, Copy)]
enum Level {
    Log,
    Info,
    Debug,
    Warn,
    Error,
}

/// The names of the methods of [`Level`], in its order.
const LEVEL_METHODS: [&CStr; 5] = [c"log", c"info", c"debug", c"warn", c"error"];

/// A stream of a console. The values are the descriptors of the process's streams.
#[derive(Clone, Copy, PartialEq)]
enum Output {
    Stdout = 1,
    Stderr = 2,
}

impl Output {
    /// The name of the stream on `process`.
    fn name(self) -> &'static CStr {
        match self {
            Output::Stdout => c"stdout",
            Output::Stderr => c"stderr",
        }
    }
}

impl Level {
    /// The diagnostics channel on which the method publishes its arguments.
    fn topic(self) -> Topic {
        match self {
            Level::Log => Topic::ConsoleLog,
            Level::Info => Topic::ConsoleInfo,
            Level::Debug => Topic::ConsoleDebug,
            Level::Warn => Topic::ConsoleWarn,
            Level::Error => Topic::ConsoleError,
        }
    }

    fn output(self) -> Output {
        match self {
            Level::Log | Level::Info | Level::Debug => Output::Stdout,
            Level::Warn | Level::Error => Output::Stderr,
        }
    }
}

/// The state of a console.
#[core_runtime::jsclass(hidden)]
pub(crate) struct ConsoleState {
    /// The streams. Those of the global console are `undefined` until they are read.
    stdout: Heap<Value>,
    stderr: Heap<Value>,
    /// The `inspectOptions` option: an object, a `Map` from a stream to its options, or
    /// `undefined`.
    inspect_options: Heap<Value>,
    /// The runtime's methods for each [`Level`] if this is the global console, and empty
    /// otherwise.
    runtime_methods: Vec<Heap<Value>>,
    /// The getters of `process.stdout` and `process.stderr` that create the streams, for the global
    /// console.
    stream_getters: Vec<Heap<Value>>,
    /// The `write` method of `Writable` from when the global console was set up.
    stream_write: Heap<Value>,
    /// Whether exceptions from writing are thrown.
    #[no_trace]
    throws: bool,
    /// How many spaces `group` adds.
    #[no_trace]
    group_width: usize,
    /// How many spaces each line starts with.
    #[no_trace]
    indentation: usize,
    /// How often `count` was called with each label.
    #[no_trace]
    counts: HashMap<String, u64>,
    /// When the timer of each label started, in nanoseconds of the monotonic clock.
    #[no_trace]
    timers: HashMap<String, u64>,
}

#[core_runtime::jsmethods]
impl ConsoleState {}

/// The methods of the object `console.context()` returns, in V8's order.
const CONTEXT_METHODS: [&CStr; 22] = [
    c"dir",
    c"dirXml",
    c"table",
    c"groupEnd",
    c"clear",
    c"count",
    c"countReset",
    c"profile",
    c"profileEnd",
    c"debug",
    c"error",
    c"info",
    c"log",
    c"warn",
    c"trace",
    c"group",
    c"groupCollapsed",
    c"assert",
    c"time",
    c"timeLog",
    c"timeEnd",
    c"timeStamp",
];

/// The body of the console methods that only report to V8's inspector: does nothing.
fn inspector_only(
    _scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    Ok(js::value::undefined())
}

/// `console.context(name)`: a console whose methods only report to V8's inspector, so they do
/// nothing.
fn context(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let context = Object::new_plain(scope)?;
    for name in CONTEXT_METHODS {
        let method = Function::new_callback(scope, name, 0, inspector_only, ())?;
        context.set_property(scope, name, *method)?;
    }
    context.to_jsval_raw_throwing(scope)
}

/// `console.createTask(name)`: a task whose `run(f)` calls `f`. The stack of the call isn't
/// recorded.
fn create_task(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let name = args.get(0);
    if !name.is_string() || is_str(scope, name, c"")? {
        let message = c"First argument must be a non-empty string.";
        return Err(js::error::throw_plain_error(scope, message));
    }
    let task = Object::new_plain(scope)?;
    let run = Function::new_callback(scope, c"run", 0, run_task, ())?;
    task.set_property(scope, c"run", *run)?;
    task.to_jsval_raw_throwing(scope)
}

/// `task.run(f)` of a task that [`create_task`] returned: the result of `f()`.
fn run_task(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    if !js::function::is_callable(args.get(0)) {
        let message = c"First argument must be a function.";
        return Err(js::error::throw_plain_error(scope, message));
    }
    let undefined = HandleValue::undefined();
    let result = Function::call(scope, undefined, args.get(0), js::function::EmptyArgs)?;
    Ok(result.get())
}

/// Define the methods of V8's console that Node.js leaves as they are on `console`.
fn define_inspector_methods(scope: &Scope<'_>, console: Object<'_>) -> Result<(), ExnThrown> {
    let methods: [(&CStr, u32, js::function::Callback); 5] = [
        (c"profile", 0, inspector_only),
        (c"profileEnd", 0, inspector_only),
        (c"timeStamp", 0, inspector_only),
        (c"context", 1, context),
        (c"createTask", 1, create_task),
    ];
    for (name, nargs, body) in methods {
        let method = Function::new_callback(scope, name, nargs, body, ())?;
        console.set_property(scope, name, *method)?;
    }
    Ok(())
}

/// Register `Console`, and replace the methods of `global`'s `console`, if it has one, with
/// Node.js's.
pub(crate) fn install(scope: &Scope<'_>, global: Object<'_>) -> Result<(), ExnThrown> {
    ConsoleState::add_to_global(scope, global);
    let class = console_class::register(scope)?;
    let Some(console) = global.obj(scope, c"console")? else {
        return Ok(());
    };
    js::class::register_realm_object::<GlobalConsole>(scope, console);
    let mut methods = Vec::with_capacity(LEVEL_METHODS.len());
    for name in LEVEL_METHODS {
        methods.push(console.val(scope, name)?);
    }
    let process = global_process(scope)?;
    let mut getters = Vec::with_capacity(2);
    for output in [Output::Stdout, Output::Stderr] {
        let id = js::class::get_or_init_property_id(scope, output.name())?;
        let getter = process
            .own_property_descriptor(scope, id)?
            .and_then(|property| property.getter);
        getters.push(match getter {
            Some(getter) => getter.to_jsval_throwing(scope)?,
            None => HandleValue::undefined(),
        });
    }
    let write = crate::stream::writable_class::prototype_object(scope)?.val(scope, c"write")?;
    let state = js::class::create_instance_with::<ConsoleStateImpl>(scope, |_| ConsoleStateImpl {
        runtime_methods: methods
            .iter()
            .map(|method| Heap::from(method.get()))
            .collect(),
        stream_getters: getters
            .iter()
            .map(|getter| Heap::from(getter.get()))
            .collect(),
        stream_write: Heap::from(write.get()),
        group_width: 2,
        ..Default::default()
    })?;
    js::class::set_state_handle(scope, console, state.as_object())?;
    let proto = console_class::prototype_object(scope)?;
    for key in proto.own_enumerable_keys(scope)? {
        bind_method(scope, proto, console, key)?;
    }
    define_streams(scope, console)?;
    define_inspector_methods(scope, console)?;
    console.set_property(scope, c"Console", class)
}

/// Define the method `source[key]` on `console`, bound to `console` and named `key`.
fn bind_method(
    scope: &Scope<'_>,
    source: Object<'_>,
    console: Object<'_>,
    key: HandleValue<'_>,
) -> Result<(), ExnThrown> {
    let id = scope.root_id(js::id::value_to_id(scope, key)?);
    let method = source.get_property_by_id(scope, id)?;
    let method = Object::from_jsval_throwing(scope, method, ())?;
    let bound = Function::call_by_name(scope, method.handle(), c"bind", &[console])?;
    let bound = Object::from_jsval_throwing(scope, bound, ())?;
    let read_only = js::class_spec::JSPROP_READONLY as u32;
    bound.define_property(scope, c"name", key, read_only)?;
    console.set_property_by_id(scope, id, bound)
}

/// Define the accessors `_stdout` and `_stderr` of `console`.
fn define_streams(scope: &Scope<'_>, console: Object<'_>) -> Result<(), ExnThrown> {
    for (name, output) in [(c"_stdout", Output::Stdout), (c"_stderr", Output::Stderr)] {
        let payload = output as i32;
        let getter = Function::new_callback(scope, name, 0, get_stream, payload)?;
        let setter = Function::new_callback(scope, name, 1, set_stream, payload)?;
        console.define_accessor(scope, name, Some(*getter), Some(*setter), 0)?;
    }
    Ok(())
}

/// The stream of an accessor [`define_streams`] created with `payload`.
fn payload_output(payload: HandleValue<'_>) -> Output {
    if payload.to_int32() == Output::Stderr as i32 {
        Output::Stderr
    } else {
        Output::Stdout
    }
}

/// The getter of `_stdout` and `_stderr`.
fn get_stream(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let this = crate::support::this_object(scope, &args)?;
    let state = console_class::state_of(scope, this)?;
    Ok(stream_of(scope, &state, payload_output(payload))?.get())
}

/// The setter of `_stdout` and `_stderr`.
fn set_stream(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let this = crate::support::this_object(scope, &args)?;
    let state = console_class::state_of(scope, this)?;
    set_stream_of(&state, payload_output(payload), args.get(0));
    Ok(js::value::undefined())
}

/// `Console[Symbol.hasInstance](value)`: whether `value` is a console, including the global one.
fn has_instance(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let is_console = match Object::from_value(scope, args.get(0)) {
        Ok(value) => console_class::try_state_of(scope, value)?.is_some(),
        Err(_) => false,
    };
    Ok(js::value::from_bool(is_console))
}

/// The stream `output` of the console with `state`, as last read or assigned. The global console
/// reads it from `process` until it is an object.
fn stream_of<'s>(
    scope: &'s Scope<'_>,
    state: &ConsoleState<'_>,
    output: Output,
) -> Result<HandleValue<'s>, ExnThrown> {
    let (stream, global) = {
        let data = state.data();
        let stream = match output {
            Output::Stdout => data.stdout.get(scope),
            Output::Stderr => data.stderr.get(scope),
        };
        (stream, !data.runtime_methods.is_empty())
    };
    if !global || to_boolean(stream) {
        return Ok(stream);
    }
    let stream = global_process(scope)?.val(scope, output.name())?;
    set_stream_of(state, output, stream);
    Ok(stream)
}

fn set_stream_of(state: &ConsoleState<'_>, output: Output, stream: HandleValue<'_>) {
    let data = state.data();
    match output {
        Output::Stdout => data.stdout.set(stream.get()),
        Output::Stderr => data.stderr.set(stream.get()),
    }
}

/// The runtime's method for `level` if it writes what the stream of `level` would: for the global
/// console, while `process` hasn't created the stream, or while the stream is the one `process`
/// created, is writable, has an empty buffer and has the `write` method of `Writable`.
fn runtime_method<'s>(
    scope: &'s Scope<'_>,
    state: &ConsoleState<'_>,
    level: Level,
) -> Result<Option<HandleValue<'s>>, ExnThrown> {
    let output = level.output();
    let (method, getter, stream, write) = {
        let data = state.data();
        let Some(method) = data.runtime_methods.get(level as usize) else {
            return Ok(None);
        };
        let (getter, stream) = match output {
            Output::Stdout => (&data.stream_getters[0], &data.stdout),
            Output::Stderr => (&data.stream_getters[1], &data.stderr),
        };
        (
            method.get(scope),
            getter.get(scope),
            stream.get(scope),
            data.stream_write.get(scope),
        )
    };
    let stream = if to_boolean(stream) {
        stream
    } else {
        let id = js::class::get_or_init_property_id(scope, output.name())?;
        let Some(property) = global_process(scope)?.own_property_descriptor(scope, id)? else {
            return Ok(None);
        };
        match (property.value, property.getter) {
            (Some(stream), _) => stream,
            (None, Some(current)) => {
                let unused = getter.is_object() && getter.to_object() == current.as_raw();
                return Ok(unused.then_some(method));
            }
            (None, None) => return Ok(None),
        }
    };
    let Ok(stream) = Object::from_value(scope, stream) else {
        return Ok(None);
    };
    let original = stream.flag(scope, c"_isStdio")?
        && stream.num(scope, c"fd")? == f64::from(output as i32)
        && js::comparison::strictly_equal(scope, stream.val(scope, c"write")?, write)?
        && stream.flag(scope, c"writable")?
        && stream.num(scope, c"writableLength")? == 0.0;
    Ok(original.then_some(method))
}

/// `text` with every line indented by `indentation` spaces. Throws a `RangeError` if the result
/// exceeds the maximum length of a string in V8.
fn indented<'t>(
    scope: &Scope<'_>,
    text: &'t str,
    indentation: usize,
) -> Result<Cow<'t, str>, ExnThrown> {
    if indentation == 0 {
        return Ok(Cow::Borrowed(text));
    }
    let lines = text.split('\n');
    let length = lines
        .clone()
        .count()
        .saturating_mul(indentation)
        .saturating_add(text.len());
    let mut out = string_with_capacity(scope, length)?;
    for (index, line) in lines.enumerate() {
        if index != 0 {
            out.push('\n');
        }
        out.extend(std::iter::repeat_n(' ', indentation));
        out.push_str(line);
    }
    Ok(Cow::Owned(out))
}

/// An empty string with room for `length` bytes. Throws a `RangeError` if `length` exceeds the
/// maximum length of a string in V8.
fn string_with_capacity(scope: &Scope<'_>, length: usize) -> Result<String, ExnThrown> {
    const MAX_LENGTH: usize = (1 << 29) - 24;
    if length > MAX_LENGTH {
        return Err(js::error::RangeError("Invalid string length".into()).throw(scope));
    }
    let mut out = String::new();
    out.try_reserve_exact(length)
        .map_err(|_| OutOfMemory.throw(scope))?;
    Ok(out)
}

/// Node.js's `kWriteToConsole`: write `text`, indented for the current group, and a newline to the
/// stream of `level`.
fn write_message(
    scope: &Scope<'_>,
    this: Object<'_>,
    level: Level,
    text: &str,
) -> Result<(), ExnThrown> {
    let state = console_class::state_of(scope, this)?;
    let (indentation, throws) = {
        let data = state.data();
        (data.indentation, data.throws)
    };
    let text = indented(scope, text, indentation)?;
    if let Some(method) = runtime_method(scope, &state, level)? {
        let text: &str = &text;
        Function::call(scope, this, method, &[text])?;
        return Ok(());
    }
    let stream = stream_of(scope, &state, level.output())?;
    let stream = Object::from_jsval_throwing(scope, stream, ())?;
    let line = format!("{text}\n").to_jsval_throwing(scope)?;
    if throws {
        Function::call_by_name(scope, stream.handle(), c"write", &[line])?;
        return Ok(());
    }
    // A stream can be any object with a `write` method, so it may have no listeners.
    let emitter = has_method(scope, stream, c"listenerCount")?;
    if let Err(ExnThrown) = write_line(scope, stream, line, emitter) {
        if crate::errors::is_stack_overflow_pending(scope) {
            return Err(ExnThrown);
        }
        js::exception::take_pending_or_undefined(scope);
    }
    if emitter {
        crate::events::listen(scope, stream, c"removeListener", c"error", nop(scope)?)?;
    }
    Ok(())
}

/// Write `line` to `stream`, with a listener for an `error` event if `stream` is an `emitter`
/// without one.
fn write_line(
    scope: &Scope<'_>,
    stream: Object<'_>,
    line: HandleValue<'_>,
    emitter: bool,
) -> Result<(), ExnThrown> {
    if emitter {
        ignore_next_error(scope, stream)?;
    }
    let handler = Function::new_callback(scope, c"", 1, write_finished, stream)?;
    let handler = handler.to_jsval_throwing(scope)?;
    Function::call_by_name(scope, stream.handle(), c"write", &[line, handler])?;
    Ok(())
}

/// Ignore the next `error` event of `stream` if nothing listens for it.
fn ignore_next_error(scope: &Scope<'_>, stream: Object<'_>) -> Result<(), ExnThrown> {
    let error = js::class::get_or_init_atom(scope, c"error")?;
    if crate::events::listener_count(scope, stream, error)? == 0.0 {
        crate::events::listen(scope, stream, c"once", c"error", nop(scope)?)?;
    }
    Ok(())
}

/// The callback of a write, whose payload is the stream: if the write failed and the stream is
/// still going to emit the error, ignore the event.
fn write_finished(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    if !args.get(0).is_null_or_undefined() {
        let stream = js::function::cast_payload::<js::Object>(scope, payload);
        let emitted = match stream.obj(scope, c"_writableState")? {
            Some(state) => state.flag(scope, c"errorEmitted")?,
            None => true,
        };
        if !emitted {
            ignore_next_error(scope, stream)?;
        }
    }
    Ok(js::value::undefined())
}

/// `options` changed by the `inspectOptions` option for the stream `output`.
fn with_inspect_options(
    scope: &Scope<'_>,
    state: &ConsoleState<'_>,
    output: Output,
    options: InspectOptions,
) -> Result<InspectOptions, ExnThrown> {
    let given = state.data().inspect_options.get(scope);
    let Ok(given) = Object::from_value(scope, given) else {
        return Ok(options);
    };
    let given = match given.cast::<js::Map>() {
        Ok(map) => {
            let stream = stream_of(scope, state, output)?;
            match Object::from_value(scope, map.lookup(scope, stream)?) {
                Ok(given) => given,
                Err(_) => return Ok(options),
            }
        }
        Err(_) => given,
    };
    options.read(scope, given)
}

/// `args` formatted as `util.format` formats them, with the console's inspect options for
/// `output`.
fn format_message(
    scope: &Scope<'_>,
    this: Object<'_>,
    output: Output,
    args: &[HandleValue<'_>],
) -> Result<String, ExnThrown> {
    let state = console_class::state_of(scope, this)?;
    if state.data().inspect_options.get(scope).is_undefined() {
        return crate::inspect::format_current(scope, args);
    }
    let options = InspectOptions::current(scope)?;
    let options = with_inspect_options(scope, &state, output, options)?;
    crate::inspect::format(scope, args, &options)
}

/// Write `args` as the method of `level` does. A subscriber of the level's diagnostics channel gets
/// them as an array first, and can change what is written by changing the array.
fn write_formatted(
    scope: &Scope<'_>,
    this: Object<'_>,
    level: Level,
    args: &[HandleValue<'_>],
) -> Result<(), ExnThrown> {
    let topic = level.topic();
    let published;
    let args = if topic.is_active() {
        let array = js::Array::with_contents(scope, args)?.to_jsval_throwing(scope)?;
        publish_value(scope, topic, array)?;
        published = list_from_array_like(scope, array)?;
        &published
    } else {
        args
    };
    let text = format_message(scope, this, level.output(), args)?;
    write_message(scope, this, level, &text)
}

/// `label` as a string, `default` if it is `undefined`.
fn label_text(scope: &Scope<'_>, label: Option<HandleValue<'_>>) -> Result<String, ExnThrown> {
    match label {
        Some(label) if !label.is_undefined() => String::from_jsval_throwing(scope, label, ()),
        _ => Ok("default".into()),
    }
}

/// Call `this.log` with the time since the timer `label` started and `data`. Emits a warning and
/// returns `false` if there is no such timer.
fn log_timer(
    scope: &Scope<'_>,
    this: Object<'_>,
    method: &str,
    label: &str,
    data: &[HandleValue<'_>],
) -> Result<bool, ExnThrown> {
    let state = console_class::state_of(scope, this)?;
    let start = state.data().timers.get(label).copied();
    let Some(start) = start else {
        let message = format!("No such label '{label}' for {method}");
        crate::process::emit_warning(scope, &message, "Warning")?;
        return Ok(false);
    };
    let elapsed = platform::clock::monotonic_ns().saturating_sub(start);
    let mut args = vec![
        "%s: %s".to_jsval_throwing(scope)?,
        label.to_jsval_throwing(scope)?,
        format_time(elapsed as f64 / 1e6).to_jsval_throwing(scope)?,
    ];
    args.extend_from_slice(data);
    Function::call_by_name(scope, this.handle(), c"log", &args)?;
    Ok(true)
}

/// Node.js's `formatTime`: a duration of `ms` milliseconds in the largest fitting unit.
fn format_time(ms: f64) -> String {
    const SECOND: f64 = 1000.0;
    const MINUTE: f64 = 60.0 * SECOND;
    const HOUR: f64 = 60.0 * MINUTE;
    if ms < SECOND {
        let rounded: f64 = format!("{ms:.3}").parse().unwrap_or(ms);
        return format!("{}ms", crate::errors::number_to_string(rounded));
    }
    if ms < MINUTE {
        return format!("{:.3}s", ms / SECOND);
    }
    let hours = (ms / HOUR).floor();
    let minutes = (ms % HOUR / MINUTE).floor();
    let seconds = ms % MINUTE / SECOND;
    if hours != 0.0 {
        format!("{hours}:{minutes:02}:{seconds:06.3} (h:mm:ss.mmm)")
    } else {
        format!("{minutes}:{seconds:06.3} (m:ss.mmm)")
    }
}

/// A column of a table: its header, and its cells with their row numbers, which ascend. Rows
/// without a cell are empty.
struct Column {
    header: String,
    cells: Vec<(usize, String)>,
}

impl Column {
    fn new(header: &str) -> Self {
        Self {
            header: header.into(),
            cells: Vec::new(),
        }
    }

    /// Add the cell of `row`, replacing the one added last if that is in the same row.
    fn add(&mut self, row: usize, text: String) {
        match self.cells.last_mut() {
            Some((last, cell)) if *last == row => *cell = text,
            _ => self.cells.push((row, text)),
        }
    }
}

/// Node.js's `cli_table`: a table of `columns` with `rows` rows below the header.
fn render_table(scope: &Scope<'_>, columns: &[Column], rows: usize) -> Result<String, ExnThrown> {
    use crate::inspect::string_width;
    let widths: Vec<usize> = columns
        .iter()
        .map(|column| {
            let cells = column.cells.iter().map(|(_, text)| string_width(text));
            cells.fold(string_width(&column.header), usize::max)
        })
        .collect();
    let line: usize = widths.iter().map(|width| width + 3).sum::<usize>() + 2;
    // A character can take more bytes than columns, so the string can still grow.
    let mut out = string_with_capacity(scope, line.saturating_mul(rows.saturating_add(4)))?;
    render_divider(&mut out, &widths, ['┌', '┬', '┐']);
    out.push('\n');
    render_row(
        &mut out,
        &widths,
        columns.iter().map(|column| column.header.as_str()),
    );
    render_divider(&mut out, &widths, ['├', '┼', '┤']);
    out.push('\n');
    let mut next = vec![0; columns.len()];
    for index in 0..rows {
        let cells =
            columns
                .iter()
                .zip(&mut next)
                .map(|(column, next)| match column.cells.get(*next) {
                    Some((row, text)) if *row == index => {
                        *next += 1;
                        text.as_str()
                    }
                    _ => "",
                });
        render_row(&mut out, &widths, cells);
    }
    render_divider(&mut out, &widths, ['└', '┴', '┘']);
    Ok(out)
}

/// Append a horizontal line with the characters `ends` at its start, between columns and at its end.
fn render_divider(out: &mut String, widths: &[usize], ends: [char; 3]) {
    let [left, middle, right] = ends;
    out.push(left);
    for (index, width) in widths.iter().enumerate() {
        if index != 0 {
            out.push(middle);
        }
        out.extend(std::iter::repeat_n('─', width + 2));
    }
    out.push(right);
}

/// Append a line of `cells`, padded to `widths`.
fn render_row<'t>(out: &mut String, widths: &[usize], cells: impl Iterator<Item = &'t str>) {
    out.push_str("│ ");
    for (index, (cell, width)) in cells.zip(widths).enumerate() {
        if index != 0 {
            out.push_str(" │ ");
        }
        out.push_str(cell);
        out.extend(std::iter::repeat_n(
            ' ',
            width - crate::inspect::string_width(cell),
        ));
    }
    out.push_str(" │\n");
}

/// The key `name` as an array index, which comes before other keys in property order.
fn array_index(name: &str) -> Option<u32> {
    let index: u32 = name.parse().ok()?;
    (index != u32::MAX && index.to_string() == name).then_some(index)
}

/// The table `console.table` writes for `data`, with the columns `properties` if given, or `None`
/// for a value that it logs instead.
fn table_text(
    scope: &Scope<'_>,
    this: Object<'_>,
    data: HandleValue<'_>,
    properties: Option<&[HandleValue<'_>]>,
) -> Result<Option<String>, ExnThrown> {
    let Ok(data) = Object::from_value(scope, data) else {
        return Ok(None);
    };
    let class = crate::inspect::es_class(scope, data);
    if data.is_callable() || matches!(class, ESClass::MapIterator | ESClass::SetIterator) {
        return Ok(None);
    }
    let state = console_class::state_of(scope, this)?;
    let cell = |value: HandleValue<'_>| -> Result<String, ExnThrown> {
        let mut options = InspectOptions::current(scope)?;
        options.depth = Some(0.0);
        if let Ok(object) = Object::from_value(scope, value) {
            let nested = !object.is_callable()
                && !js::Array::is_array_or_array_proxy(scope, object.handle())?
                && !js::ArrayBufferView::from_object(object)
                    .is_some_and(|view| view.view_kind().is_typed_array())
                && string_keys(scope, object)?.len() > 2;
            if nested {
                options.depth = Some(-1.0);
            }
        }
        options.max_array_length = 3.0;
        options.break_length = f64::INFINITY;
        let options = with_inspect_options(scope, &state, Output::Stdout, options)?;
        crate::inspect::inspect(scope, value, options)
    };
    let mut values = Column::new("Values");

    if let Ok(map) = data.cast::<js::Map>() {
        let mut index = Column::new("(iteration index)");
        let mut keys = Column::new("Key");
        for (row, (key, value)) in map.entries_vec(scope)?.into_iter().enumerate() {
            index.add(row, row.to_string());
            keys.add(row, cell(key)?);
            values.add(row, cell(value)?);
        }
        let rows = index.cells.len();
        return render_table(scope, &[index, keys, values], rows).map(Some);
    }
    if let Ok(set) = data.cast::<js::Set>() {
        let mut index = Column::new("(iteration index)");
        for (row, value) in set.first_values(scope, u32::MAX)?.into_iter().enumerate() {
            index.add(row, row.to_string());
            values.add(row, cell(value)?);
        }
        let rows = index.cells.len();
        return render_table(scope, &[index, values], rows).map(Some);
    }

    let mut index = Column::new("(index)");
    let mut columns: Vec<Column> = Vec::new();
    let mut positions: HashMap<String, usize> = HashMap::new();
    let rows = string_keys(scope, data)?;
    for (row, &row_key) in rows.iter().enumerate() {
        index.add(row, String::from_jsval_throwing(scope, row_key, ())?);
        let id = scope.root_id(js::id::value_to_id(scope, row_key)?);
        let value = data.get_property_by_id(scope, id)?;
        let item = Object::from_value(scope, value).ok();
        let own_keys;
        let keys = match (properties, item) {
            (Some(properties), _) => properties,
            (None, Some(item)) => {
                own_keys = string_keys(scope, item)?;
                &own_keys[..]
            }
            (None, None) => {
                values.add(row, cell(value)?);
                continue;
            }
        };
        for &key in keys {
            let name = String::from_jsval_throwing(scope, key, ())?;
            let position = *positions.entry(name).or_insert_with_key(|name| {
                columns.push(Column::new(name));
                columns.len() - 1
            });
            let id = scope.root_id(js::id::value_to_id(scope, key)?);
            let text = match item {
                Some(item) if item.has_own_property_by_id(scope, id)? => {
                    cell(item.get_property_by_id(scope, id)?)?
                }
                _ => String::new(),
            };
            columns[position].add(row, text);
        }
    }
    columns.sort_by_key(|column| match array_index(&column.header) {
        Some(index) => (0, index),
        None => (1, 0),
    });
    columns.insert(0, index);
    if !values.cells.is_empty() {
        columns.push(values);
    }
    render_table(scope, &columns, rows.len()).map(Some)
}

/// The own enumerable string keys of `object`, as `Object.keys` returns them.
fn string_keys<'s>(
    scope: &'s Scope<'_>,
    object: Object<'_>,
) -> Result<Vec<HandleValue<'s>>, ExnThrown> {
    let mut keys = object.own_enumerable_keys(scope)?;
    keys.retain(|key| !key.is_symbol());
    Ok(keys)
}

/// `Console`. Each instance has its methods as own properties bound to it, so they also work when
/// they are called without it.
#[core_runtime::jsfunction_class(
    name = "Console",
    state = "ConsoleState",
    self_construct,
    invalid_this = "crate::errors::invalid_this"
)]
pub mod console_class {
    use super::*;

    /// <https://nodejs.org/api/console.html#new-consolestdout-stderr-ignoreerrors>
    #[constructor(length = 1)]
    pub fn init(
        scope: &Scope<'_>,
        this: Object<'_>,
        options: Option<HandleValue<'_>>,
        stderr: Option<HandleValue<'_>>,
        ignore_errors: Option<HandleValue<'_>>,
    ) -> Result<(), Thrown> {
        let undefined = HandleValue::undefined();
        let stdout = options.unwrap_or(undefined);
        let options = match Object::from_value(scope, stdout) {
            Ok(options) if !has_method(scope, options, c"write")? => Some(options),
            _ => None,
        };
        let [stdout, stderr, ignore_errors, color_mode, inspect_options, group_width] =
            match options {
                Some(options) => [
                    options.val(scope, c"stdout")?,
                    options.val(scope, c"stderr")?,
                    options.val(scope, c"ignoreErrors")?,
                    options.val(scope, c"colorMode")?,
                    options.val(scope, c"inspectOptions")?,
                    options.val(scope, c"groupIndentation")?,
                ],
                None => [
                    scope.root_value(stdout.get()),
                    scope.root_value(stderr.unwrap_or(undefined).get()),
                    scope.root_value(ignore_errors.unwrap_or(undefined).get()),
                    undefined,
                    undefined,
                    undefined,
                ],
            };
        let stderr = if stderr.is_undefined() {
            stdout
        } else {
            stderr
        };
        for (stream, name) in [(stdout, "stdout"), (stderr, "stderr")] {
            let writable = match Object::from_value(scope, stream) {
                Ok(object) => has_method(scope, object, c"write")?,
                Err(_) => false,
            };
            if !writable {
                return Err(NodeError::new(
                    ErrorKind::TypeError,
                    "ERR_CONSOLE_WRITABLE_STREAM",
                    format!("Console expects a writable stream instance for {name}"),
                )
                .into());
            }
        }
        let known_color_mode = color_mode.is_undefined()
            || color_mode.is_boolean()
            || is_str(scope, color_mode, c"auto")?;
        if !known_color_mode {
            let reason = "must be one of: 'auto', true, false";
            return Err(
                NodeError::invalid_arg_value(scope, "colorMode", color_mode, reason).into(),
            );
        }
        let group_width = if group_width.is_undefined() {
            2.0
        } else {
            validate_integer(scope, group_width, "groupIndentation", 0.0, 1000.0)?
        };
        if !inspect_options.is_undefined() {
            let name = "options.inspectOptions";
            let given = validate_plain_object(scope, inspect_options, name, false)?;
            let all: Vec<HandleValue<'_>> = match given.cast::<js::Map>() {
                Ok(map) => {
                    let entries = map.entries_vec(scope)?;
                    entries.into_iter().map(|(_, options)| options).collect()
                }
                Err(_) => vec![inspect_options],
            };
            for options in all {
                let options = Object::from_jsval_throwing(scope, options, ())?;
                if !options.val(scope, c"colors")?.is_undefined() && !color_mode.is_undefined() {
                    return Err(NodeError::new(
                        ErrorKind::TypeError,
                        "ERR_INCOMPATIBLE_OPTION_PAIR",
                        "Option \"options.inspectOptions.color\" cannot be used in combination \
                         with option \"colorMode\"",
                    )
                    .into());
                }
            }
        }
        {
            let state = state_of(scope, this)?;
            let mut data = state.data_mut();
            data.stdout.set(stdout.get());
            data.stderr.set(stderr.get());
            data.inspect_options.set(inspect_options.get());
            data.throws = !ignore_errors.is_undefined() && !to_boolean(ignore_errors);
            data.group_width = group_width as usize;
        }
        // The methods are read from `this`, so those a subclass overrides are bound too.
        for key in prototype_object(scope)?.own_enumerable_keys(scope)? {
            bind_method(scope, this, this, key)?;
        }
        define_streams(scope, this)?;
        let tag = js::symbol::get_well_known_key(scope, SymbolCode::toStringTag);
        let read_only = js::class_spec::JSPROP_READONLY as u32;
        this.define_value_by_id(scope, scope.root_id(tag), "console", read_only)?;
        Ok(())
    }

    /// <https://nodejs.org/api/console.html#consolelogdata-args>
    pub fn log(
        scope: &Scope<'_>,
        this: Object<'_>,
        args: RestArgs<HandleValue<'_>>,
    ) -> Result<(), ExnThrown> {
        write_formatted(scope, this, Level::Log, &args)
    }

    /// <https://nodejs.org/api/console.html#consoleinfodata-args>
    pub fn info(
        scope: &Scope<'_>,
        this: Object<'_>,
        args: RestArgs<HandleValue<'_>>,
    ) -> Result<(), ExnThrown> {
        write_formatted(scope, this, Level::Info, &args)
    }

    /// <https://nodejs.org/api/console.html#consoledebugdata-args>
    pub fn debug(
        scope: &Scope<'_>,
        this: Object<'_>,
        args: RestArgs<HandleValue<'_>>,
    ) -> Result<(), ExnThrown> {
        write_formatted(scope, this, Level::Debug, &args)
    }

    /// <https://nodejs.org/api/console.html#consolewarndata-args>
    pub fn warn(
        scope: &Scope<'_>,
        this: Object<'_>,
        args: RestArgs<HandleValue<'_>>,
    ) -> Result<(), ExnThrown> {
        write_formatted(scope, this, Level::Warn, &args)
    }

    /// <https://nodejs.org/api/console.html#consoleerrordata-args>
    pub fn error(
        scope: &Scope<'_>,
        this: Object<'_>,
        args: RestArgs<HandleValue<'_>>,
    ) -> Result<(), ExnThrown> {
        write_formatted(scope, this, Level::Error, &args)
    }

    /// <https://nodejs.org/api/console.html#consoledirobj-options>
    #[method(length = 2)]
    pub fn dir(
        scope: &Scope<'_>,
        this: Object<'_>,
        object: Option<HandleValue<'_>>,
        options: Option<HandleValue<'_>>,
    ) -> Result<(), ExnThrown> {
        let state = state_of(scope, this)?;
        let mut shown = InspectOptions::current(scope)?;
        shown.custom_inspect = false;
        shown = with_inspect_options(scope, &state, Output::Stdout, shown)?;
        if let Some(Ok(options)) = options.map(|options| Object::from_value(scope, options)) {
            shown = shown.read(scope, options)?;
        }
        let object = object.unwrap_or(HandleValue::undefined());
        let text = crate::inspect::inspect(scope, object, shown)?;
        write_message(scope, this, Level::Log, &text)
    }

    /// <https://nodejs.org/api/console.html#consoletimelabel>
    pub fn time(
        scope: &Scope<'_>,
        this: Object<'_>,
        label: Option<HandleValue<'_>>,
    ) -> Result<(), ExnThrown> {
        let label = label_text(scope, label)?;
        let state = state_of(scope, this)?;
        if state.data().timers.contains_key(&label) {
            let message = format!("Label '{label}' already exists for console.time()");
            return crate::process::emit_warning(scope, &message, "Warning");
        }
        let now = platform::clock::monotonic_ns();
        state.data_mut().timers.insert(label, now);
        Ok(())
    }

    /// <https://nodejs.org/api/console.html#consoletimeendlabel>
    pub fn time_end(
        scope: &Scope<'_>,
        this: Object<'_>,
        label: Option<HandleValue<'_>>,
    ) -> Result<(), ExnThrown> {
        let label = label_text(scope, label)?;
        if log_timer(scope, this, "console.timeEnd()", &label, &[])? {
            state_of(scope, this)?.data_mut().timers.remove(&label);
        }
        Ok(())
    }

    /// <https://nodejs.org/api/console.html#consoletimeloglabel-data>
    pub fn time_log(
        scope: &Scope<'_>,
        this: Object<'_>,
        label: Option<HandleValue<'_>>,
        data: RestArgs<HandleValue<'_>>,
    ) -> Result<(), ExnThrown> {
        let label = label_text(scope, label)?;
        log_timer(scope, this, "console.timeLog()", &label, &data)?;
        Ok(())
    }

    /// <https://nodejs.org/api/console.html#consoletracemessage-args>: the stack is formatted by
    /// `Error.prepareStackTrace` if that is a function.
    pub fn trace(
        scope: &Scope<'_>,
        this: Object<'_>,
        args: RestArgs<HandleValue<'_>>,
    ) -> Result<(), ExnThrown> {
        let message = format_message(scope, this, Output::Stderr, &args)?;
        let error = Object::new_plain(scope)?;
        error.set_property(scope, c"name", "Trace")?;
        error.set_property(scope, c"message", message.as_str())?;
        let error_class = crate::stack_trace::error_constructor(scope)?;
        Function::call_by_name(scope, error_class.handle(), c"captureStackTrace", &[error])?;
        let stack = error.val(scope, c"stack")?;
        Function::call_by_name(scope, this.handle(), c"error", &[stack])?;
        Ok(())
    }

    /// <https://nodejs.org/api/console.html#consoleassertvalue-message>
    #[method(length = 1)]
    pub fn assert(
        scope: &Scope<'_>,
        this: Object<'_>,
        value: Option<HandleValue<'_>>,
        args: RestArgs<HandleValue<'_>>,
    ) -> Result<(), ExnThrown> {
        if value.is_some_and(to_boolean) {
            return Ok(());
        }
        let mut message = Vec::with_capacity(args.len() + 1);
        match args.split_first() {
            Some((first, rest)) if first.is_string() => {
                let text = String::from_jsval_throwing(scope, *first, ())?;
                message.push(format!("Assertion failed: {text}").to_jsval_throwing(scope)?);
                message.extend_from_slice(rest);
            }
            _ => {
                message.push("Assertion failed".to_jsval_throwing(scope)?);
                message.extend_from_slice(&args);
            }
        }
        Function::call_by_name(scope, this.handle(), c"warn", &message)?;
        Ok(())
    }

    /// <https://nodejs.org/api/console.html#consoleclear>
    pub fn clear(scope: &Scope<'_>, this: Object<'_>) -> Result<(), ExnThrown> {
        let state = state_of(scope, this)?;
        let stdout = stream_of(scope, &state, Output::Stdout)?;
        let Ok(stdout) = Object::from_value(scope, stdout) else {
            return Ok(());
        };
        if !crate::support::truthy(scope, stdout, c"isTTY")? {
            return Ok(());
        }
        let term = match global_process(scope)?.obj(scope, c"env")? {
            Some(env) => env.val(scope, c"TERM")?,
            None => HandleValue::undefined(),
        };
        if !is_str(scope, term, c"dumb")? {
            // Move the cursor to the top left corner, then clear everything below it.
            for sequence in ["\x1b[1;1H", "\x1b[0J"] {
                Function::call_by_name(scope, stdout.handle(), c"write", &[sequence])?;
            }
        }
        Ok(())
    }

    /// <https://nodejs.org/api/console.html#consolecountlabel>
    pub fn count(
        scope: &Scope<'_>,
        this: Object<'_>,
        label: Option<HandleValue<'_>>,
    ) -> Result<(), ExnThrown> {
        let label = label_text(scope, label)?;
        let count = {
            let state = state_of(scope, this)?;
            let mut data = state.data_mut();
            let count = data.counts.entry(label.clone()).or_insert(0);
            *count += 1;
            *count
        };
        let text = format!("{label}: {count}");
        Function::call_by_name(scope, this.handle(), c"log", &[text.as_str()])?;
        Ok(())
    }

    /// <https://nodejs.org/api/console.html#consolecountresetlabel>
    pub fn count_reset(
        scope: &Scope<'_>,
        this: Object<'_>,
        label: Option<HandleValue<'_>>,
    ) -> Result<(), ExnThrown> {
        let label = label_text(scope, label)?;
        let removed = state_of(scope, this)?.data_mut().counts.remove(&label);
        if removed.is_none() {
            let message = format!("Count for '{label}' does not exist");
            crate::process::emit_warning(scope, &message, "Warning")?;
        }
        Ok(())
    }

    /// <https://nodejs.org/api/console.html#consolegrouplabel>
    pub fn group(
        scope: &Scope<'_>,
        this: Object<'_>,
        label: RestArgs<HandleValue<'_>>,
    ) -> Result<(), ExnThrown> {
        if !label.is_empty() {
            Function::call_by_name(scope, this.handle(), c"log", &label[..])?;
        }
        let state = state_of(scope, this)?;
        let mut data = state.data_mut();
        data.indentation = data.indentation.saturating_add(data.group_width);
        Ok(())
    }

    /// <https://nodejs.org/api/console.html#consolegroupend>
    pub fn group_end(scope: &Scope<'_>, this: Object<'_>) -> Result<(), ExnThrown> {
        let state = state_of(scope, this)?;
        let mut data = state.data_mut();
        data.indentation = data.indentation.saturating_sub(data.group_width);
        Ok(())
    }

    /// <https://nodejs.org/api/console.html#consoletabletabulardata-properties>: an iterator of a
    /// `Map` or `Set` is logged, since its entries can't be read without advancing it.
    #[method(length = 2)]
    pub fn table(
        scope: &Scope<'_>,
        this: Object<'_>,
        data: Option<HandleValue<'_>>,
        properties: Option<HandleValue<'_>>,
    ) -> Result<(), Thrown> {
        let data = data.unwrap_or(HandleValue::undefined());
        let properties = match properties {
            Some(properties) if !properties.is_undefined() => {
                let elements = crate::support::array_elements(scope, properties)?;
                Some(elements.ok_or_else(|| {
                    let expected = "an instance of Array";
                    NodeError::invalid_arg_type(scope, "properties", expected, properties)
                })?)
            }
            _ => None,
        };
        match table_text(scope, this, data, properties.as_deref())? {
            Some(text) => {
                Function::call_by_name(scope, this.handle(), c"log", &[text.as_str()])?;
            }
            None => {
                Function::call_by_name(scope, this.handle(), c"log", &[data])?;
            }
        }
        Ok(())
    }

    /// Define the aliases `dirxml` and `groupCollapsed`, and `Console[Symbol.hasInstance]`.
    #[setup]
    pub fn setup(scope: &Scope<'_>, ctor: Object<'_>, proto: Object<'_>) -> Result<(), ExnThrown> {
        proto.set_property(scope, c"dirxml", proto.val(scope, c"log")?)?;
        proto.set_property(scope, c"groupCollapsed", proto.val(scope, c"group")?)?;
        let function = Function::new_callback(scope, c"[Symbol.hasInstance]", 1, has_instance, ())?;
        let key = js::symbol::get_well_known_key(scope, SymbolCode::hasInstance);
        let attrs = js::class_spec::JSPROP_PERMANENT | js::class_spec::JSPROP_READONLY;
        ctor.define_value_by_id(scope, scope.root_id(key), *function, attrs.into())
    }
}
