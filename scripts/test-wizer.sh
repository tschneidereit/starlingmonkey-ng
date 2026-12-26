#!/usr/bin/env bash
#
# Test the Wizer pre-initialization path end to end.
#
# The component exports `wizer-initialize`, which `wasmtime wizer` runs before snapshotting the
# instance's state. This script builds the component, snapshots it, and serves the snapshot.
#
# Usage:
#   ./scripts/test-wizer.sh            # build the component, then run every case
#   ./scripts/test-wizer.sh --no-build # reuse the component already in target/
#
# `WASM_TARGET` selects the target, as `p2`, `p3` or a full triple. It defaults to `p3`. The cases
# of leftover work and pending timers use `--node-compat`, and are skipped for p2, which doesn't
# support it. The timer case also needs one instance to serve several requests, which only p3
# components do.
#
# Requires `wasmtime` on PATH (for both the `wizer` subcommand and `serve`).

set -euo pipefail

cd "$(dirname "$0")/.."
. scripts/wasm-target.sh

TARGET="$(wasm_target "${WASM_TARGET:-p3}")"
COMPONENT="${CARGO_TARGET_DIR:-target}/$TARGET/debug/starling.wasm"
WASI_FLAGS=(-Scli=y,inherit-env=y,http=y)

if [[ "${1:-}" != "--no-build" ]]; then
    cargo build --target "$TARGET" --features debugmozjs -p starlingmonkey
fi

if ! command -v wasmtime >/dev/null; then
    echo "wasmtime is not on PATH" >&2
    exit 1
fi
if [[ ! -f "$COMPONENT" ]]; then
    echo "no component at $COMPONENT; run without --no-build" >&2
    exit 1
fi
COMPONENT="$(cd "$(dirname "$COMPONENT")" && pwd)/$(basename "$COMPONENT")"

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
cd "$WORK"

failures=0
check() {
    local name="$1" expected="$2" actual="$3"
    if [[ "$actual" == *"$expected"* ]]; then
        echo "ok   - $name"
    else
        echo "FAIL - $name"
        echo "         expected to contain: $expected"
        echo "         got:                 $actual"
        failures=$((failures + 1))
    fi
}

# Snapshot $2 (a config for STARLINGMONKEY_CONFIG) into $1. Prints wizer's own output; returns
# wizer's exit status.
#
# `--keep-init-func` keeps the init export. Wizer drops it by default, which leaves the component
# referring to a core export that no longer exists ("core instance N has no export named
# `wizer-initialize`"), and the snapshot then fails to load.
snapshot() {
    local out="$1" config="$2"
    wasmtime wizer --keep-init-func=true -o "$out" --dir=.::/cwd --dir=. "${WASI_FLAGS[@]}" \
        --env STARLINGMONKEY_CONFIG="$config" "$COMPONENT" 2>&1
}

# GET $1, retrying until the server responds. Prints the response body, or a marker if none came.
first_get() {
    local body
    for _ in $(seq 1 100); do
        if body="$(curl -sf --max-time 5 "$1" 2>/dev/null)"; then
            printf '%s' "$body"
            return
        fi
        sleep 0.2
    done
    printf '<no response>'
}

# Serve $1 with config $2 on port $3 and GET /. Prints the response body, or a marker if none came.
serve_and_get() {
    local component="$1" config="$2" port="$3"
    STARLINGMONKEY_CONFIG="$config" wasmtime serve --dir=.::/cwd --dir=. "${WASI_FLAGS[@]}" \
        --addr "127.0.0.1:$port" "$component" >"serve-$port.log" 2>&1 &
    local server=$!
    local body
    body="$(first_get "http://127.0.0.1:$port/")"
    kill "$server" 2>/dev/null || true
    wait "$server" 2>/dev/null || true
    printf '%s' "$body"
}

# Serve $1 and GET / $4 times, a second apart, from one instance. Prints each response body on a
# line of its own, or a marker for a request that got none. With more than one worker thread,
# wasmtime starts another instance for a request that arrives while the first runs guest code, such
# as a timer.
serve_and_get_spaced() {
    local component="$1" config="$2" port="$3" count="$4"
    TOKIO_WORKER_THREADS=1 STARLINGMONKEY_CONFIG="$config" wasmtime serve --dir=.::/cwd --dir=. "${WASI_FLAGS[@]}" \
        --idle-instance-timeout 60s --addr "127.0.0.1:$port" "$component" \
        >"serve-$port.log" 2>&1 &
    local server=$!
    first_get "http://127.0.0.1:$port/"
    printf '\n'
    for _ in $(seq 2 "$count"); do
        sleep 1
        curl -sf --max-time 5 "http://127.0.0.1:$port/" 2>/dev/null || printf '<no response>'
        printf '\n'
    done
    # With `--idle-instance-timeout`, a server that gets SIGTERM waits for its live instances.
    kill -KILL "$server" 2>/dev/null || true
    wait "$server" 2>/dev/null || true
}

echo "# wizer snapshots"

# A snapshot has to produce a component that still loads.
cat >handler.js <<'JS'
addEventListener('fetch', (event) => event.respondWith(new Response('from-snapshot')));
JS
snapshot snap-handler.wasm "--legacy-script handler.js" >/dev/null
check "a snapshot serves the handler it was built with" \
    "from-snapshot" \
    "$(serve_and_get snap-handler.wasm "--legacy-script handler.js" 18351)"

# The startup gate, at the point where it keeps a broken build from being deployed at all.
cat >no-listener.js <<'JS'
globalThis.ready = true;
JS
gate_output="$(snapshot snap-no-listener.wasm "--legacy-script no-listener.js" || true)"
check "a script with no fetch listener fails the snapshot" \
    "no \`fetch\` listener added during evaluation" \
    "$gate_output"

# A top-level await runs to completion while the snapshot is being taken, so the handler it
# registers afterwards is in the snapshot like any other.
cat >awaited.mjs <<'JS'
await new Promise((resolve) => setTimeout(resolve, 50));
addEventListener('fetch', (event) => event.respondWith(new Response('after-await')));
JS
snapshot snap-awaited.wasm "awaited.mjs" >/dev/null
check "a top-level await finishes before the snapshot rather than being refused" \
    "after-await" \
    "$(serve_and_get snap-awaited.wasm "awaited.mjs" 18352)"

# An `async` function that the top level calls without awaiting it can add the handler too.
cat >late.mjs <<'JS'
async function main() {
    await new Promise((resolve) => setTimeout(resolve, 50));
    addEventListener('fetch', (event) => event.respondWith(new Response('added late')));
}
main();
JS
snapshot snap-late.wasm "late.mjs" >/dev/null
check "a snapshot waits for a handler added by an async function" \
    "added late" \
    "$(serve_and_get snap-late.wasm "late.mjs" 18358)"

# Evaluation has finished by snapshot time, so the gate also refuses a listener-less module that
# awaits first.
cat >awaited-no-listener.mjs <<'JS'
await new Promise((resolve) => setTimeout(resolve, 50));
globalThis.ready = true;
JS
gate_output="$(snapshot snap-awaited-no-listener.wasm "awaited-no-listener.mjs" || true)"
check "a listener-less script is refused even when it awaits first" \
    "no \`fetch\` listener added during evaluation" \
    "$gate_output"

if [[ "$TARGET" == wasm32-wasip2 ]]; then
    echo "SKIP - the cases that use --node-compat, which wasm32-wasip2 doesn't support"
else

# Work other than timers that the top level leaves behind once it has finished evaluating is
# refused, with the stack that created it. With `--node-compat`, a port with a `message` listener
# is such work. The timer next to it is not listed.
cat >leftover.mjs <<'JS'
const { port1, port2 } = new MessageChannel();
port1.onmessage = () => {};
setInterval(() => {}, 10);
await new Promise((resolve) => setTimeout(resolve, 50));
addEventListener('fetch', (event) => event.respondWith(new Response('ok')));
JS
leftover_output="$(snapshot snap-leftover.wasm "--node-compat leftover.mjs" || true)"
check "background work left by the top level fails the snapshot" \
    "a queued \`MessagePort\` task, created at:" \
    "$leftover_output"
check "the refusal names where the work was created" \
    "leftover.mjs:2:" \
    "$leftover_output"
if [[ "$leftover_output" == *"timer"* ]]; then
    echo "FAIL - the refusal doesn't list timers"
    echo "         got: $leftover_output"
    failures=$((failures + 1))
else
    echo "ok   - the refusal doesn't list timers"
fi

# Work that finishes by itself runs before the snapshot. The application here listens after it read a
# file, and reads another afterwards.
cat >late-listen.mjs <<'JS'
import { readFile } from 'node:fs/promises';
import http from 'node:http';
let after = 'not read';
async function main() {
    await readFile('late-listen.mjs');
    http.createServer((request, response) => response.end(after)).listen(0);
    after = (await readFile('late-listen.mjs', 'utf8')).slice(0, 6);
}
main();
JS
snapshot snap-late-listen.wasm "--node-compat late-listen.mjs" >/dev/null
check "a snapshot waits for a late listen and the work after it" \
    "import" \
    "$(serve_and_get snap-late-listen.wasm "--node-compat late-listen.mjs" 18359)"

# A snapshot holds the timers the top level left pending. The resumed instance runs each one once the
# time it had left has passed and a request keeps the instance alive: an interval fires during a
# request and not between requests, and a timeout due 1.5 s after the snapshot fires once, by the last
# request.
cat >timers.mjs <<'JS'
globalThis.ticks = 0;
globalThis.fired = 0;
setInterval(() => { globalThis.ticks++; }, 20).unref();
setTimeout(() => { globalThis.fired++; }, 1500);
addEventListener('fetch', (event) => {
  const before = globalThis.ticks;
  event.respondWith(new Promise((resolve) => setTimeout(resolve, 200)).then(() => {
    const during = globalThis.ticks - before;
    return new Response(`before=${before} during=${during} fired=${globalThis.fired}`);
  }));
});
JS
snapshot snap-timers.wasm "--node-compat timers.mjs" >/dev/null
timer_bodies="$(serve_and_get_spaced snap-timers.wasm "--node-compat timers.mjs" 18357 4)"
before=($(sed -n 's/^before=\([0-9]*\) .*/\1/p' <<<"$timer_bodies"))
during=($(sed -n 's/.* during=\([0-9]*\) .*/\1/p' <<<"$timer_bodies"))
fired=($(sed -n 's/.* fired=\([0-9]*\)$/\1/p' <<<"$timer_bodies"))
ticking=yes
once=yes
if (( ${#before[@]} != 4 || ${#during[@]} != 4 || ${#fired[@]} != 4 )); then
    ticking=no
    once=no
else
    for i in 1 2 3; do
        (( during[i] >= 4 && before[i] <= before[i - 1] + during[i - 1] + 5 )) || ticking=no
        (( fired[i] >= fired[i - 1] )) || once=no
    done
    (( fired[0] == 0 && fired[3] == 1 )) || once=no
fi
summary="$(tr '\n' ',' <<<"$timer_bodies")"
check "an interval in a snapshot fires during requests and not between them" \
    "ticking=yes" \
    "ticking=$ticking $summary"
check "a timeout in a snapshot fires once, when its time has passed" \
    "once=yes" \
    "once=$once $summary"

fi

# The snapshot holds no host handles: libc's stdio streams, opened by a top-level write, are closed
# before it is taken, and the resumed instance opens them again on its first write.
cat >stdio.mjs <<'JS'
console.log('written under Wizer');
addEventListener('fetch', (event) => {
  console.log('written by the handler');
  event.respondWith(new Response('logged'));
});
JS
snapshot snap-stdio.wasm "stdio.mjs" >/dev/null
check "a snapshot taken after a top-level write can write again" \
    "logged" \
    "$(serve_and_get snap-stdio.wasm "stdio.mjs" 18354)"

# Host I/O that is still running 10 seconds after evaluation ended uses a handle of the snapshotting
# process. A snapshot holds memory but no handles, so the snapshot is refused. The upstream is this same component,
# answering with a promise that never settles, which keeps the fetch in flight instead of failing
# fast.
cat >hang.js <<'JS'
addEventListener('fetch', (event) => event.respondWith(new Promise(() => {})));
JS
STARLINGMONKEY_CONFIG="--legacy-script hang.js" wasmtime serve --dir=.::/cwd --dir=. \
    "${WASI_FLAGS[@]}" --addr "127.0.0.1:18356" "$COMPONENT" >hang.log 2>&1 &
hang_server=$!
# Listening but never answering is exit code 28 (timeout); 7 means nothing is there yet.
hang_ready=0
for _ in $(seq 1 100); do
    curl -s --max-time 1 "http://127.0.0.1:18356/" >/dev/null 2>&1 && break
    if [[ $? -eq 28 ]]; then hang_ready=1; break; fi
    sleep 0.2
done
if (( hang_ready )); then
    cat >inflight.mjs <<'JS'
globalThis.pending = fetch('http://127.0.0.1:18356/');
await new Promise((resolve) => setTimeout(resolve, 100));
addEventListener('fetch', (event) => event.respondWith(new Response('ok')));
JS
    check "host I/O still in flight fails the snapshot" \
        "a host operation in flight, created at:" \
        "$(snapshot snap-inflight.wasm "inflight.mjs" || true)"
else
    echo "SKIP - host I/O still in flight fails the snapshot (no hanging upstream)"
fi
# On SIGTERM, `wasmtime serve` waits for the requests in flight, and these never finish.
kill -KILL "$hang_server" 2>/dev/null || true
wait "$hang_server" 2>/dev/null || true

# A resumed instance starts from state captured in another process, so anything anchored to that
# process has to be re-established (see `register_resume_fixup`). The monotonic clock is the one
# with a visible symptom: `performance.now()` reading from the snapshot's time origin.
cat >clock.js <<'JS'
const atStartup = performance.now();
addEventListener('fetch', (event) => {
  const now = performance.now();
  const sane = (t) => (t >= 0 && t < 60000 ? 'sane' : 'stale:' + t);
  event.respondWith(new Response('startup=' + sane(atStartup) + ' now=' + sane(now)));
});
JS
snapshot snap-clock.wasm "--legacy-script clock.js" >/dev/null
check "a resumed instance's performance.now() is rebased" \
    "startup=sane now=sane" \
    "$(serve_and_get snap-clock.wasm "--legacy-script clock.js" 18353)"

# Startup code after an `await` runs in the snapshotting process and reads that process's clock,
# and the resumed instance's own reading is rebased. Neither reading may use the other process's
# time origin.
cat >clock-awaited.mjs <<'JS'
await new Promise((resolve) => setTimeout(resolve, 50));
const afterAwait = performance.now();
addEventListener('fetch', (event) => {
  const now = performance.now();
  const sane = (t) => (t >= 0 && t < 60000 ? 'sane' : 'stale:' + t);
  event.respondWith(new Response('afterAwait=' + sane(afterAwait) + ' now=' + sane(now)));
});
JS
snapshot snap-clock-awaited.wasm "clock-awaited.mjs" >/dev/null
check "post-await startup code reads a sane clock on both sides of a snapshot" \
    "afterAwait=sane now=sane" \
    "$(serve_and_get snap-clock-awaited.wasm "clock-awaited.mjs" 18355)"

echo "# CLI tools"

# A snapshot of a main module that exports `run` and registers no `fetch` listener is a CLI tool:
# `wasi:cli/run` calls `run` in the resumed instance, whose top level ran once, under Wizer.
cat >tool.mjs <<'JS'
globalThis.evaluations = (globalThis.evaluations ?? 0) + 1;
await new Promise((resolve) => setTimeout(resolve, 10));
export async function run() {
  await new Promise((resolve) => setTimeout(resolve, 10));
  console.log('run called after ' + globalThis.evaluations + ' evaluation(s)');
}
JS
snapshot snap-tool.wasm "tool.mjs" >/dev/null
check "a snapshot's wasi:cli/run calls the main module's run export" \
    "run called after 1 evaluation(s)" \
    "$(wasmtime run --dir=. "${WASI_FLAGS[@]}" snap-tool.wasm 2>&1)"

# A timer the top level left pending runs while `run` does.
cat >timer-tool.mjs <<'JS'
setTimeout(() => console.log('top-level timer fired'), 20);
export async function run() {
  await new Promise((resolve) => setTimeout(resolve, 200));
  console.log('run finished');
}
JS
snapshot snap-timer-tool.wasm "timer-tool.mjs" >/dev/null
check "a snapshot's run export runs the timers the top level left pending" \
    "top-level timer fired
run finished" \
    "$(wasmtime run --dir=. "${WASI_FLAGS[@]}" snap-timer-tool.wasm 2>&1)"

# The same holds for an `-e` module, which has no file.
snapshot snap-eval-tool.wasm "-e 'export function run() { console.log(\"eval run called\"); }'" >/dev/null
check "a snapshot of an -e module calls its run export" \
    "eval run called" \
    "$(wasmtime run --dir=. "${WASI_FLAGS[@]}" snap-eval-tool.wasm 2>&1)"

# Running such a module as a plain script evaluates its top level and calls no export.
cat >plain-tool.mjs <<'JS'
console.log('top level evaluated');
export function run() {
  console.log('run called');
}
JS
plain_status=0
plain_output="$(wasmtime run --dir=. "${WASI_FLAGS[@]}" "$COMPONENT" plain-tool.mjs 2>&1)" || plain_status=$?
if (( plain_status != 0 )) || [[ "$plain_output" != *"top level evaluated"* || "$plain_output" == *"run called"* ]]; then
    echo "FAIL - a plain script's run export is not called"
    echo "         expected exit status 0 and output with only the top level's line"
    echo "         got exit status $plain_status: $plain_output"
    failures=$((failures + 1))
else
    echo "ok   - a plain script's run export is not called"
fi

echo
if (( failures > 0 )); then
    echo "$failures failure(s)"
    exit 1
fi
echo "all wizer tests passed"
