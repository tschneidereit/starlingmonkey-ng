// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Integration tests for `MessagePort` and `BroadcastChannel` behavior that WPT doesn't cover:
//! delivery across several event loops, and the members that only Node.js mode has.

// This file contains nothing platform-specific, so skip it on wasm32.
#![cfg(not(target_arch = "wasm32"))]

use std::rc::Rc;

use core_runtime::config::RuntimeConfig;
use core_runtime::event_loop::{with_event_loop, StepOutcome};
use core_runtime::invocation::{InvocationState, OwnedInvocation};
use core_runtime::runtime::{self, Runtime};
use core_runtime::test_util::{eval_and_read_out, eval_with_setup};
use js::gc::scope::Scope;

/// The script that creates a channel whose `port1` adds the messages it gets to `__out`.
const RECEIVER: &str = "globalThis.__out = [];
    globalThis.channel = new MessageChannel();
    channel.port1.onmessage = (event) => __out.push(event.data);";

fn setup() {
    runtime::register_global_initializer(web_globals::add_to_global);
}

fn new_runtime() -> Rc<Runtime> {
    setup();
    Runtime::init(&RuntimeConfig::default()).expect("runtime init")
}

/// An event loop whose tasks are traced until it is dropped.
fn new_event_loop(rt: &Rc<Runtime>) -> OwnedInvocation {
    OwnedInvocation::new(Rc::clone(rt), InvocationState::new())
}

/// Evaluate `code` with `event_loop` active.
fn eval_in(scope: &Scope<'_>, event_loop: &OwnedInvocation, code: &str) {
    with_event_loop(event_loop.state().event_loop(), |_| {
        eval_and_read_out(scope, code)
    });
}

/// Run the ready tasks of `event_loop`, and return `String(__out)`.
fn run_tasks(scope: &Scope<'_>, event_loop: &OwnedInvocation) -> String {
    with_event_loop(event_loop.state().event_loop(), |event_loop| {
        while matches!(event_loop.step(scope), StepOutcome::Progressed) {}
        eval_and_read_out(scope, "")
    })
}

/// A message whose event loop ended before its task ran isn't delivered, and the next message is
/// delivered by its own task rather than waiting for another message.
#[test]
fn a_message_abandoned_with_its_event_loop_does_not_delay_later_messages() {
    let rt = new_runtime();
    let scope = rt.default_global();
    let abandoned = new_event_loop(&rt);
    eval_in(&scope, &abandoned, RECEIVER);
    eval_in(&scope, &abandoned, "channel.port2.postMessage(1)");
    drop(abandoned);

    let event_loop = new_event_loop(&rt);
    eval_in(&scope, &event_loop, "channel.port2.postMessage(2)");
    assert_eq!(run_tasks(&scope, &event_loop), "2");
}

/// Each of two live event loops delivers the messages posted while it was active.
#[test]
fn event_loops_deliver_their_own_messages() {
    let rt = new_runtime();
    let scope = rt.default_global();
    let (first, second) = (new_event_loop(&rt), new_event_loop(&rt));
    eval_in(&scope, &first, RECEIVER);
    eval_in(&scope, &first, "channel.port2.postMessage('first')");
    eval_in(&scope, &second, "channel.port2.postMessage('second')");
    assert_eq!(run_tasks(&scope, &second), "second");
    assert_eq!(run_tasks(&scope, &first), "second,first");
}

/// A message posted without an active event loop is delivered with the next message.
#[test]
fn a_message_posted_without_an_event_loop_is_delivered_later() {
    let rt = new_runtime();
    let scope = rt.default_global();
    eval_and_read_out(&scope, RECEIVER);
    eval_and_read_out(&scope, "channel.port2.postMessage(1)");

    let event_loop = new_event_loop(&rt);
    eval_in(&scope, &event_loop, "channel.port2.postMessage(2)");
    assert_eq!(run_tasks(&scope, &event_loop), "1,2");
}

/// Transferring a port moves the messages whose tasks are queued to the new port.
#[test]
fn a_transferred_port_delivers_the_queued_messages() {
    let rt = new_runtime();
    let scope = rt.default_global();
    let event_loop = new_event_loop(&rt);
    eval_in(&scope, &event_loop, RECEIVER);
    eval_in(
        &scope,
        &event_loop,
        "channel.port2.postMessage(1);
         channel.port2.postMessage(2);
         const carrier = new MessageChannel();
         carrier.port1.onmessage = (event) => {
             event.ports[0].onmessage = (event) => __out.push(`moved ${event.data}`);
         };
         carrier.port2.postMessage(null, [channel.port1]);",
    );
    assert_eq!(run_tasks(&scope, &event_loop), "moved 1,moved 2");
}

/// The messages queued for a port are delivered after `close()`, whether it is called before the
/// first of them is delivered or by a listener.
#[test]
fn closing_a_port_delivers_its_queued_messages() {
    let rt = new_runtime();
    let scope = rt.default_global();
    let event_loop = new_event_loop(&rt);
    eval_in(&scope, &event_loop, RECEIVER);
    eval_in(
        &scope,
        &event_loop,
        "channel.port2.postMessage(1);
         channel.port1.close();
         const other = new MessageChannel();
         other.port1.onmessage = (event) => {
             __out.push(event.data);
             other.port1.close();
         };
         for (const message of [2, 3, 4]) other.port2.postMessage(message);",
    );
    assert_eq!(run_tasks(&scope, &event_loop), "1,2,3,4");
}

#[test]
fn ports_and_channels_have_no_node_methods() {
    assert_eq!(
        eval_with_setup(
            setup,
            "[MessagePort, BroadcastChannel].flatMap((type) =>
                 ['ref', 'unref', 'hasRef'].filter((name) => name in type.prototype)).length"
        ),
        "0"
    );
}
