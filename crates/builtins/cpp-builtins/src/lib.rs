// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

use std::cell::Cell;

use mozjs::jsapi::{JSContext, JSObject};
use mozjs::rust::HandleObject;

unsafe extern "C" {
    fn console_install(cx: *mut JSContext, global: *mut JSObject) -> bool;
    fn starling_set_console_sink(
        sink: unsafe extern "C" fn(*mut JSContext, u8, *const u8, usize) -> bool,
    );
    fn starling_set_console_level_prefixes(enabled: bool);
    fn starling_console_level_prefixes() -> bool;
}

/// The level of a console message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConsoleLevel {
    Log,
    Info,
    Debug,
    Warn,
    Error,
    /// `console.group`, with its label as the message.
    Group,
    /// `console.groupCollapsed`, with its label as the message.
    GroupCollapsed,
    /// `console.groupEnd`, with an empty message.
    GroupEnd,
}

/// Receives each console message in place of stdout and stderr. `cx` is the context of the
/// console call, with the caller's realm entered. `message` is the formatted message without a
/// level prefix, and can include NUL characters.
pub type ConsoleSink = fn(cx: *mut JSContext, level: ConsoleLevel, message: &str);

js::instance_local! {
    static CONSOLE_SINK: Cell<Option<ConsoleSink>> = const { Cell::new(None) };
}

/// Route console messages to `sink`, or to stdout and stderr if `sink` is `None`.
pub fn set_console_sink(sink: Option<ConsoleSink>) {
    CONSOLE_SINK.with(|slot| slot.set(sink));
    // SAFETY: the C++ side only stores the pointer.
    unsafe { starling_set_console_sink(forward_to_sink) }
}

/// Passes a console message to the sink installed by [`set_console_sink`]. Returns `false` if no
/// sink is installed. `level` is a `Console::LogType`, and `message` points to `len` bytes of
/// UTF-8 that are valid for the duration of the call.
unsafe extern "C" fn forward_to_sink(
    cx: *mut JSContext,
    level: u8,
    message: *const u8,
    len: usize,
) -> bool {
    let Some(sink) = CONSOLE_SINK.with(Cell::get) else {
        return false;
    };
    let level = match level {
        0 => ConsoleLevel::Log,
        1 => ConsoleLevel::Info,
        2 => ConsoleLevel::Debug,
        3 => ConsoleLevel::Warn,
        5 => ConsoleLevel::Group,
        6 => ConsoleLevel::GroupCollapsed,
        7 => ConsoleLevel::GroupEnd,
        _ => ConsoleLevel::Error,
    };
    let bytes = if len == 0 {
        &[][..]
    } else {
        // SAFETY: the console passes `len` bytes valid for this call.
        unsafe { std::slice::from_raw_parts(message, len) }
    };
    sink(cx, level, &String::from_utf8_lossy(bytes));
    true
}

/// Set whether `console.warn` and `console.error` messages printed to stderr start with `Warn: `
/// and `Error: `, which they do unless this turns it off. Messages a sink receives have no prefix
/// either way. The setting is process-wide.
pub fn set_console_level_prefixes(enabled: bool) {
    // SAFETY: the C++ side only stores the flag.
    unsafe { starling_set_console_level_prefixes(enabled) }
}

/// Whether messages printed to stderr start with their level (see [`set_console_level_prefixes`]).
pub fn console_level_prefixes() -> bool {
    // SAFETY: the C++ side only reads the flag.
    unsafe { starling_console_level_prefixes() }
}

/// Install all C++ builtins on the given global object.
///
/// # Safety
/// `cx` and `global` must be valid SpiderMonkey context/global pointers
/// with an active realm.
pub unsafe fn install(cx: *mut JSContext, global: HandleObject) -> bool {
    unsafe { console_install(cx, global.get()) }
}
