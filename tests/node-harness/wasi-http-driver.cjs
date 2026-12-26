// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception
//
// The content script run-node-tests.mjs serves with `--target=wasi-http`. It runs the Node.js test
// NODE_TEST_FILE names at its top level, so the test's servers get their requests from the
// `wasi:http` host, and its clients send theirs through it.
//
// The host reaches the instance on the ports of NODE_TEST_PORTS. `listen()` on any port, whose port
// a server can't know when the host listens, takes the next of them. The harness sends two requests
// that the test doesn't see: `/__harness/start` instantiates the component and keeps the instance
// alive, since the test's timers run only while something else does, and `/__harness/finish`
// ends the test as Node.js ends a process whose event loop is empty: it emits `beforeExit`, gives
// the listeners' work some time, and emits `exit`. The exit code is printed after EXIT_MARKER.

'use strict';

const fs = require('fs');
const http = require('http');
const http2 = require('http2');
const Module = require('module');

const EXIT_MARKER = '__harness_exit__ ';

// The milliseconds the work of `beforeExit` listeners gets.
const BEFORE_EXIT_TIME = 100;

// The function that writes the harness's markers, which doesn't use `process.stdout`, since tests
// replace its methods.
const { writeSync } = fs;
const print = (line) => writeSync(1, `${line}\n`);
const ports = process.env.NODE_TEST_PORTS.split(',').map(Number);
const test = process.env.NODE_TEST_FILE;

let started = true;
try {
  fs.closeSync(fs.openSync(`${process.env.NODE_TEST_DIR}/.harness-started`, 'wx'));
} catch {
  // The host started another instance, which doesn't have the test's state.
  started = false;
  print('__harness_second_instance__');
}

let exited = false;
// Resolves the promise that keeps the instance alive, which would be garbage collected if nothing
// referenced it.
let letGo;
const { exit, emit, listenerCount } = process;
const later = setTimeout;
function finish(code) {
  if (code !== undefined) process.exitCode = code;
  if (!process._exiting) {
    process._exiting = true;
    try {
      emit.call(process, 'exit', process.exitCode || 0);
    } catch (error) {
      console.error('Uncaught', error);
      process.exitCode = 1;
    }
  }
  if (!exited) {
    exited = true;
    print(EXIT_MARKER + (process.exitCode || 0));
  }
  exit.call(process);
}
process.exit = finish;

globalThis.addEventListener('fetch', (event) => {
  const { pathname } = new URL(event.request.url);
  if (!pathname.startsWith('/__harness/')) return;
  event.stopImmediatePropagation();
  event.respondWith(new Response('ok'));
  if (pathname === '/__harness/start') event.waitUntil(new Promise((resolve) => (letGo = resolve)));
  if (pathname !== '/__harness/finish') return;
  emit.call(process, 'beforeExit', process.exitCode || 0);
  event.waitUntil(new Promise((resolve) => later(resolve, BEFORE_EXIT_TIME)).then(() => finish()));
});

// An uncaught exception ends a Node.js process, but not a served instance.
process.on('uncaughtExceptionMonitor', (error) => {
  if (listenerCount.call(process, 'uncaughtException') > 0 || process.hasUncaughtExceptionCaptureCallback()) return;
  console.error('Uncaught', error);
  finish(1);
});

// The host accepts HTTP/2 connections without TLS too. The class of the servers isn't exported.
for (const proto of [http.Server.prototype, Object.getPrototypeOf(http2.createServer())]) {
  const { listen } = proto;
  proto.listen = function(...args) {
    const [first] = args;
    if (first === undefined || first === null || typeof first === 'function') args.unshift(ports.shift());
    else if (first === 0 || first === '0') args[0] = ports.shift();
    else if (typeof first === 'object' && !first.path && !Number(first.port)) args[0] = { ...first, port: ports.shift() };
    return Reflect.apply(listen, this, args);
  };
}

if (started) {
  process.argv[1] = test;
  if (test.endsWith('.mjs')) {
    import(test).catch((error) => {
      console.error('Uncaught', error);
      finish(1);
    });
  } else {
    Module._load(test, null, true);
  }
}
