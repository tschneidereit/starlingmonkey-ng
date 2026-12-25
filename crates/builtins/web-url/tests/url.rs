// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

// This file contains nothing platform-specific, so skip it on wasm32.
#![cfg(not(target_arch = "wasm32"))]

use core_runtime::test_util::eval_with_setup;

fn setup() {
    core_runtime::runtime::register_global_initializer(|scope, global| {
        web_url::add_to_global(scope, global);
    });
}

fn eval(code: &str) -> String {
    eval_with_setup(setup, code)
}

// The WPT `url/` tests cover the rest of `URL` and `URLSearchParams`.

#[test]
fn url_search_params_iterator_is_not_a_global() {
    assert_eq!(
        eval("typeof globalThis['URLSearchParams Iterator']"),
        "undefined"
    );
    assert_eq!(
        eval("Object.prototype.toString.call(new URLSearchParams('a=1').entries())"),
        "[object URLSearchParams Iterator]"
    );
}

#[test]
fn url_to_string_returns_the_href() {
    assert_eq!(
        eval("new URL('https://example.com/path?q=1#h').toString()"),
        "https://example.com/path?q=1#h"
    );
}

#[test]
fn url_constructor_rejects_an_invalid_base() {
    assert_eq!(
        eval("try { new URL('/path', 'not a url'); 'no-throw' } catch (e) { e.constructor.name }"),
        "TypeError"
    );
}

#[test]
fn url_search_params_keys_and_values() {
    assert_eq!(
        eval(
            "let p = new URLSearchParams('a=1&b=2'); \
             JSON.stringify([Array.from(p.keys()), Array.from(p.values())])"
        ),
        "[[\"a\",\"b\"],[\"1\",\"2\"]]"
    );
}

/// With a third argument, the second argument of the `URLPattern` constructor is the base URL,
/// even if it is an object or `undefined`.
#[test]
fn url_pattern_with_three_arguments_converts_the_second_to_a_base_url() {
    assert_eq!(
        eval(
            "new URLPattern('/x', { toString: () => 'https://example.com' }, \
             { ignoreCase: true }).hostname"
        ),
        "example.com"
    );
    for arguments in [
        "{ pathname: '/x' }, undefined, {}",
        "{ pathname: '/x' }, null, undefined",
        "'https://example.com/x', undefined, undefined",
    ] {
        assert_eq!(
            eval(&format!(
                "try {{ new URLPattern({arguments}); 'no-throw' }} catch (e) {{ e.name }}"
            )),
            "TypeError",
            "{arguments}"
        );
    }
    assert_eq!(
        eval("new URLPattern({ pathname: '/x' }, undefined).pathname"),
        "/x"
    );
}

/// A `]` without an earlier `[` leaves the constructor string parser's bracket depth nonzero, so the
/// port stays part of the hostname, which is then invalid.
#[test]
fn url_pattern_with_an_unmatched_bracket_in_the_hostname_throws() {
    assert_eq!(
        eval(
            "try { new URLPattern('https://ex]ample.com:80/x'); 'created' } \
             catch (error) { error.constructor.name }"
        ),
        "TypeError"
    );
}
