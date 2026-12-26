// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! [`EventTarget`](https://dom.spec.whatwg.org/#interface-eventtarget) interface.
//!
//! EventTarget is the base interface for all objects that can receive events
//! and have listeners attached. This includes standalone `EventTarget` objects,
//! and types that inherit from it (e.g., AbortSignal).

use std::cell::Cell;

use core_runtime::webidl_interface;
use core_runtime::webidl_methods;
use js::class::member_site;
use js::error::{throw_binding_error, BindingError, ExnThrown, MemberKind, ThrowException};
use js::gc::handle::Heap;
use js::gc::scope::Scope;
use js::prelude::HandleValue;
use js::Object;

use super::algorithms;
use super::event::Event;
use crate::dom_exception::DOMExceptionError;
use crate::events::event::EventFlags;

/// An event listener stored in an EventTarget's event listener list.
///
/// <https://dom.spec.whatwg.org/#concept-event-listener>
#[js::must_root]
#[derive(core_runtime::Traceable)]
pub(crate) struct EventListener {
    /// Identity used to re-locate this listener in the live list during
    /// dispatch.
    #[no_trace]
    pub(crate) id: u64,
    #[no_trace]
    pub(crate) event_type: String,
    /// The `EventListener` callback object: a callable, or an object with a
    /// `handleEvent` method. Listener identity is compared by reading this
    /// Heap's live pointer ([`Heap::as_ptr`]), so it stays correct across a
    /// compacting GC. For a weak listener, this is a `WeakRef` to the callback object.
    pub(crate) callback: Heap<js::object::Object>,
    /// Whether this is a weak listener, which the registered [`ListenerExtension`]'s
    /// `weak_listener_key` option adds.
    #[no_trace]
    pub(crate) weak: bool,
    /// Whether this listener runs after `stopImmediatePropagation()`, as the registered
    /// [`ListenerExtension`]'s `resist_stop_propagation_key` option requests.
    #[no_trace]
    pub(crate) resists_stop: bool,
    #[no_trace]
    pub(crate) capture: bool,
    #[no_trace]
    pub(crate) passive: Option<bool>,
    #[no_trace]
    pub(crate) once: bool,
    /// Whether this is the listener of an event handler, whose `callback` is the handler's value.
    /// Such a listener is never `once`, `capture` or `passive`, and `addEventListener` and
    /// `removeEventListener` neither match nor remove it.
    #[no_trace]
    pub(crate) handler: bool,
}

/// Convert the `EventListener?` argument `callback` of the method `member`: `None` for `null` and
/// `undefined`, the object for any object, and the binding error of an invalid second argument
/// for anything else.
fn event_listener_argument<'s>(
    scope: &'s Scope<'_>,
    callback: HandleValue<'_>,
    member: &'static str,
) -> Result<Option<Object<'s>>, ExnThrown> {
    if callback.is_null_or_undefined() {
        return Ok(None);
    }
    Object::from_raw_value(scope, *callback)
        .map(Some)
        .map_err(|_| {
            let error = BindingError::InvalidArgument {
                index: 1,
                value: callback,
                message: c"event listener must be an object",
            };
            let site = member_site::<EventTargetImpl>(member, MemberKind::Method);
            throw_binding_error(scope, &site, error)
        })
}

/// The options of the registered [`ListenerExtension`] in `addEventListener`'s `options`: the
/// retainer of the weak listener they add, which is `None` unless the `weak_listener_key` option is
/// truthy, and whether the `resist_stop_propagation_key` option is truthy. `None` and `false`
/// without an extension or if `options` isn't an object.
fn extension_options<'s>(
    scope: &'s Scope<'_>,
    options: Option<HandleValue<'_>>,
) -> Result<(Option<HandleValue<'s>>, bool), ExnThrown> {
    let Some(extension) = EXTENSION.with(Cell::get) else {
        return Ok((None, false));
    };
    let Some(options) = options.and_then(|options| Object::from_raw_value(scope, *options).ok())
    else {
        return Ok((None, false));
    };
    let retainer = options.get_property_by_id(scope, extension.weak_listener_key.id(scope)?)?;
    let resists_stop =
        options.get_property_by_id(scope, extension.resist_stop_propagation_key.id(scope)?)?;
    Ok((
        js::conversion::to_boolean(retainer).then_some(retainer),
        js::conversion::to_boolean(resists_stop),
    ))
}

/// What an embedding adds to `addEventListener`, which [`register_listener_extension`]
/// registers. While an extension is registered, an exception a listener throws is rethrown in the
/// global's tick queue instead of being printed.
pub struct ListenerExtension {
    /// The listener limit of a new `EventTarget` other than an `AbortSignal`, whose limit is 0.
    pub default_max_listeners: fn() -> f64,
    /// Called when `addEventListener` adds a listener for an event type to `target` that has more
    /// listeners for the type than the target's limit, with the event type, the number of its
    /// listeners and the limit. A limit of 0 disables the call. After a call, the extension isn't
    /// called for the target again until [`EventTarget::set_max_listeners`] sets a limit.
    pub max_listeners_exceeded:
        fn(&Scope<'_>, &EventTarget<'_>, &str, usize, f64) -> Result<(), ExnThrown>,
    /// The key of the `addEventListener` option that adds a weak listener. A truthy value of the
    /// option must be an object, the listener's retainer. A weak listener holds its callback
    /// through a `WeakRef`, and the retainer keeps the callback alive. A retainer keeps only the
    /// callback of the last weak listener added with it alive. A weak listener whose callback was
    /// collected is removed from the list when a listener of its type is added or removed, or an
    /// event of its type is dispatched. Weak listeners need [`js::weak_ref::register_realm`] in
    /// their realm.
    pub weak_listener_key: &'static js::symbol::CachedSymbol,
    /// The key of the `addEventListener` option that, if truthy, makes the listener run even if an
    /// earlier listener called `stopImmediatePropagation()`.
    pub resist_stop_propagation_key: &'static js::symbol::CachedSymbol,
}

js::instance_local! {
    /// The extension [`register_listener_extension`] registered.
    static EXTENSION: Cell<Option<&'static ListenerExtension>> = const { Cell::new(None) };
}

/// Register `extension`, replacing any extension registered before. The `EventTarget`s created
/// before the first registration have a limit of 0.
pub fn register_listener_extension(extension: &'static ListenerExtension) {
    EXTENSION.with(|cell| cell.set(Some(extension)));
}

/// Whether an extension is registered.
pub(crate) fn has_listener_extension() -> bool {
    EXTENSION.with(Cell::get).is_some()
}

/// The listener limit of an `EventTarget`, as Node.js's `kMaxEventTargetListeners` and
/// `kMaxEventTargetListenersWarned` hold it.
#[derive(Clone, Copy)]
pub(crate) struct ListenerLimit {
    /// The number of listeners per event type above which the [`ListenerExtension`] is called. 0
    /// disables the call.
    max: f64,
    /// Whether the extension was called since the limit was set.
    warned: bool,
}

impl ListenerLimit {
    /// A limit of `max` listeners.
    pub(crate) const fn new(max: f64) -> Self {
        ListenerLimit { max, warned: false }
    }
}

impl Default for ListenerLimit {
    /// The registered extension's default limit, or 0 without an extension.
    fn default() -> Self {
        let max = EXTENSION
            .with(Cell::get)
            .map_or(0.0, |extension| (extension.default_max_listeners)());
        ListenerLimit::new(max)
    }
}

/// <https://dom.spec.whatwg.org/#interface-eventtarget>
#[webidl_interface]
pub struct EventTarget {
    /// <https://dom.spec.whatwg.org/#eventtarget-event-listener-list>
    pub(crate) event_listener_list: Vec<EventListener>,
    /// The limit on the listeners per event type.
    #[no_trace]
    pub(crate) listener_limit: ListenerLimit,
}

#[webidl_methods]
impl EventTarget {
    /// <https://dom.spec.whatwg.org/#dom-eventtarget-eventtarget>
    #[constructor]
    pub fn new() -> Self {
        // Step 1: Do nothing.
        EventTargetImpl {
            event_listener_list: Vec::new(),
            listener_limit: ListenerLimit::default(),
        }
    }

    /// <https://dom.spec.whatwg.org/#dom-eventtarget-addeventlistener>
    #[method]
    pub fn add_event_listener(
        &self,
        scope: &Scope<'_>,
        event_type: String,
        callback: HandleValue<'_>,
        options: Option<HandleValue<'_>>,
    ) -> Result<(), ExnThrown> {
        // Step 1: Let _capture_, _passive_, _once_, and _signal_ be the result of `flattening more`
        //         _options_. This converts the `signal` member and may throw a TypeError, which
        //         must happen even when `callback` is null.
        let flattened = algorithms::flatten_more_options(scope, options)?;
        let (retainer, resists_stop) = extension_options(scope, options)?;

        let Some(callback) = event_listener_argument(scope, callback, "addEventListener")? else {
            return Ok(());
        };

        // Step 2: `Add an event listener` with `this` and an `event listener` whose `type` is
        //         _type_, `callback` is _callback_, `capture` is _capture_, `passive` is _passive_,
        //         `once` is _once_, and `signal` is _signal_.
        let added = algorithms::add_an_event_listener(
            scope,
            self,
            &event_type,
            callback,
            flattened.capture,
            flattened.passive,
            flattened.once,
            flattened.signal,
            retainer,
            resists_stop,
        )?;
        if event_type == "message" {
            crate::messaging::message_port::message_listeners_changed(self, true);
        }
        if added {
            self.check_listener_limit(scope, &event_type)?;
        }
        Ok(())
    }

    /// Call the [`ListenerExtension`] if `event_type` has more listeners than the limit allows,
    /// the limit is above 0 and the extension wasn't called since the limit was set.
    fn check_listener_limit(&self, scope: &Scope<'_>, event_type: &str) -> Result<(), ExnThrown> {
        let Some(extension) = EXTENSION.with(Cell::get) else {
            return Ok(());
        };
        let (count, max) = {
            let mut data = self.data_mut();
            let limit = data.listener_limit;
            if limit.max <= 0.0 || limit.warned {
                return Ok(());
            }
            let count = data
                .event_listener_list
                .iter()
                .filter(|listener| listener.event_type == event_type)
                .count();
            if count as f64 <= limit.max {
                return Ok(());
            }
            data.listener_limit.warned = true;
            (count, limit.max)
        };
        (extension.max_listeners_exceeded)(scope, self, event_type, count, max)
    }

    /// <https://dom.spec.whatwg.org/#dom-eventtarget-removeeventlistener>
    #[method]
    pub fn remove_event_listener(
        &self,
        scope: &Scope<'_>,
        event_type: String,
        callback: HandleValue<'_>,
        options: Option<HandleValue<'_>>,
    ) -> Result<(), ExnThrown> {
        // Step 1: Let _capture_ be the result of `flattening` _options_.
        let capture = algorithms::flatten_options(scope, options)?;

        let Some(callback) = event_listener_argument(scope, callback, "removeEventListener")?
        else {
            return Ok(());
        };

        // Step 2: If `this`'s `event listener list` `contains` an `event listener` whose `type`
        //         is _type_, `callback` is _callback_, and `capture` is _capture_, then `remove an
        //         event listener` with `this` and that `event listener`.
        algorithms::remove_an_event_listener(scope, self, &event_type, &callback, capture)
    }

    /// <https://dom.spec.whatwg.org/#dom-eventtarget-dispatchevent>
    #[method]
    pub fn dispatch_event(&self, scope: &Scope<'_>, event: Event<'_>) -> Result<bool, ExnThrown> {
        // Step 1: If _event_'s `dispatch flag` is set, or if its `initialized flag` is not set,
        //         then `throw` an "``InvalidStateError``" ``DOMException``.
        if event.is_dispatching() || !event.is_initialized() {
            return Err(DOMExceptionError::new(
                "InvalidStateError",
                "The event is already being dispatched or has not been initialized",
            )
            .throw(scope));
        }

        // Step 2: Initialize _event_'s ``isTrusted`` attribute to false.
        event.data_mut().flags.remove(EventFlags::TRUSTED);

        // Step 3: Return the result of `dispatching` _event_ to `this`.
        algorithms::dispatch(scope, &event, self, algorithms::ScriptStackState::NonEmpty)
    }

    /// Dispatches `event` on `self` without marking it as untrusted.
    ///
    /// Use this when implementing other builtins that need to dispatch events as part of
    /// their function.
    ///
    /// Returns `Err` without a pending exception if a listener failed without one, as terminated
    /// JavaScript does.
    pub fn dispatch_trusted(
        &self,
        scope: &Scope<'_>,
        event: Event<'_>,
        script_stack_state: algorithms::ScriptStackState,
    ) -> Result<(), ExnThrown> {
        // Clients can use `event.is_canceled()` to check if the event was canceled.
        algorithms::dispatch(scope, &event, self, script_stack_state)?;
        Ok(())
    }

    /// The callbacks of the listeners for `event_type`, including an event handler's, in the
    /// order of the event listener list. Weak listeners whose callback was collected are left
    /// out.
    pub fn listeners_for<'r>(
        &self,
        scope: &'r Scope<'_>,
        event_type: &str,
    ) -> Result<Vec<Object<'r>>, ExnThrown> {
        let stored: Vec<(Object<'r>, bool)> = self
            .data()
            .event_listener_list
            .iter()
            .filter(|listener| listener.event_type == event_type)
            .map(|listener| (listener.callback.get(scope), listener.weak))
            .collect();
        let mut callbacks = Vec::with_capacity(stored.len());
        for (callback, weak) in stored {
            if let Some(callback) = algorithms::listener_callback(scope, callback, weak)? {
                callbacks.push(callback);
            }
        }
        Ok(callbacks)
    }

    /// Whether any listener for `event_type` would be invoked by a dispatch.
    pub fn has_listener_for(&self, event_type: &str) -> bool {
        self.data()
            .event_listener_list
            .iter()
            .any(|listener| listener.event_type == event_type)
    }

    /// The number of entries in the event listener list, including an event handler's.
    pub fn listener_count(&self) -> usize {
        self.data().event_listener_list.len()
    }

    /// The limit on the listeners per event type, Node.js's `events.getMaxListeners(target)`.
    pub fn max_listeners(&self) -> f64 {
        self.data().listener_limit.max
    }

    /// Set the limit on the listeners per event type to `max`, as Node.js's
    /// `events.setMaxListeners(max, target)` does. The [`ListenerExtension`] can be called again
    /// afterwards.
    pub fn set_max_listeners(&self, max: f64) {
        self.data_mut().listener_limit = ListenerLimit::new(max);
    }
}
