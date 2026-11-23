# StarlingMonkey Debug

Debug JavaScript that runs in [StarlingMonkey](https://github.com/bytecodealliance/StarlingMonkey),
either in a WebAssembly component under wasmtime, Spin or another host, or in the native
`starlingmonkey` binary. The runtime is the debug adapter. This extension starts the WebAssembly
host, or the native runtime, and connects VS Code to it.

## Requirements

- VS Code 1.66 or later, in a trusted workspace. In Restricted Mode the extension is disabled, and
  the `starling` debug type doesn't exist.
- `wasmtime`, or another host such as `spin`, on `PATH`, in a version that runs WASIp3 components.
  wasmtime 49.0.0 and Spin 4.2.1 were tested.
- For scripts: the runtime component `starling.wasm`, named by the environment variable
  `STARLING_RUNTIME`. `just build-runtime` in a StarlingMonkey clone builds
  `target/wasm32-wasip3/release/starling.wasm`.
- For components: a component built with `starling-componentize --debug`.
- Node.js and npm, to build the extension.

The [native runtime](#native-runtime) needs the `starlingmonkey` binary instead of a WebAssembly
host.

## Installing

`just package-vscode-extension` in a StarlingMonkey clone builds
`crates/debugger/vscode-extension/dist/starling-debug.vsix`. Install it with **Extensions: Install
from VSIX…** in the command palette, or with `code --install-extension <path to the .vsix>`.

The CI workflow of the StarlingMonkey repository uploads the same file as the artifact
`starling-debug-vsix`, which GitHub downloads as a zip archive that contains the `.vsix`.

## Debugging a script

1. Open the folder with your script in VS Code, and open the script.
2. Click in the gutter to set a breakpoint.
3. Press F5. VS Code's built-in JavaScript debugger also handles JavaScript files, so without a
   `launch.json` VS Code asks which debugger to use. Pick **StarlingMonkey**.
4. Pick how to run the file:
   - **StarlingMonkey: Wasm CLI** runs it in `starling.wasm` under `wasmtime run`.
   - **StarlingMonkey: Wasm server** serves it in `starling.wasm` under `wasmtime serve`, on
     127.0.0.1:8080. The script starts with the first HTTP request (see
     [WebAssembly hosts](#webassembly-hosts)).
   - **StarlingMonkey: native runtime** runs it in the [native runtime](#native-runtime).

The runtime component is the first of these:

- `component` in the launch configuration.
- The environment variable `STARLING_RUNTIME` of VS Code, if it isn't empty.

If neither is set, or the file doesn't exist, the launch fails with an error.

The host mounts `cwd`, the workspace folder by default, as `/` in the guest, and the script has to
be inside it. For a file that isn't in a workspace folder, F5 uses the file's directory as `cwd`.

F5 without a `launch.json` works only in a JavaScript file. To keep a configuration, or to debug
TypeScript, add `.vscode/launch.json`. For TypeScript, `program` is the compiled script, and
breakpoints in the TypeScript source bind through the script's source map.

```jsonc
{
  "version": "0.2.0",
  "configurations": [
    {
      "type": "starling",
      "request": "launch",
      "name": "StarlingMonkey: Wasm CLI",
      "wasmHost": "wasmtime",
      "program": "${file}"
    },
    {
      "type": "starling",
      "request": "launch",
      "name": "StarlingMonkey: Wasm server",
      "wasmHost": "wasmtime-serve",
      "program": "${workspaceFolder}/server.js",
      "component": "/path/to/StarlingMonkey/target/wasm32-wasip3/release/starling.wasm"
    }
  ]
}
```

`runtimeArgs` are StarlingMonkey options, one per array element. **Run Without Debugging**
(Ctrl+F5) runs the script without `--debug`, and shows its output in the debug console.

## WebAssembly hosts

If `wasmHost` is set, the extension starts a WebAssembly host that runs `component`. It listens for
debuggees on a free loopback port, and passes `connect:127.0.0.1:<port>` to the guest in the
environment variable `STARLING_DEBUG`. If `program` is set, it also passes the `--debug` option,
`runtimeArgs` and `program` to `starling.wasm` in `STARLINGMONKEY_CONFIG` and in the guest's
arguments. Each instance that connects is debugged in a session of its own, shown under the
host's session.

The guest is one of these:

- `starling.wasm` with `program`. `program` is the script's path inside the guest. The built-in
  `wasmtime` and `wasmtime-serve` arguments mount `cwd`, the workspace folder by default, as `/`,
  so `<workspace folder>/main.js` is `/main.js`. A `program` inside `cwd` on the client, such as
  `${file}`, is translated to its guest path.
- A component built with `--debug`:
  `starling-componentize --export-http componentize --debug app.js -o app.wasm`. The
  componentizer's runtime must be built for wasm32-wasip3. A component built without `--debug`,
  or a snapshot taken without `--debug`, ignores `STARLING_DEBUG` and runs without connecting.

```jsonc
{
  "type": "starling",
  "request": "launch",
  "name": "StarlingMonkey: Wasm component",
  "wasmHost": "wasmtime-serve",
  "component": "${workspaceFolder}/app.wasm"
}
```

HTTP hosts such as `wasmtime-serve` run no guest code before the first HTTP request. Until one
arrives, no instance connects, and breakpoints stay unverified. Send a request to the host's HTTP
address: <http://127.0.0.1:8080/> for `wasmtime-serve`, or the address set in `httpAddress`. The debug console of the host's session shows the address. If no
debuggee has connected 5 seconds after the host started, the console also lists what a debuggee
needs.

The built-in hosts run these commands. `${debugEnvArgs}` becomes `--env` followed by `STARLING_DEBUG=connect:127.0.0.1:<port>`, and with `program` also by
`--env STARLINGMONKEY_CONFIG=<options>`. `${programArgs}` becomes the `--debug` option,
`runtimeArgs` and `program`.

| `wasmHost` | Command |
|---|---|
| `wasmtime` | `wasmtime run -Shttp=y,inherit-network=y,allow-ip-name-lookup=y --dir ${workingDirectory}::/ ${debugEnvArgs} ${component} ${programArgs}` |
| `wasmtime-serve` | `wasmtime serve -Scli=y,inherit-network=y,allow-ip-name-lookup=y --addr ${httpAddress} --max-instance-reuse-count 100000 --dir ${workingDirectory}::/ ${debugEnvArgs} ${component}` |

With `program` under the built-in `wasmtime` and `wasmtime-serve` arguments, the sessions of the
debuggees map `cwd` on the client to `/` in the guest, unless `localRoot` or `remoteRoot` is set.
A stop in a file without breakpoints then opens the file on the client. A component built with
`--debug` names its scripts `/` followed by their paths relative to the componentizer's
`--base-directory`, which defaults to the directory of the input file. For such a stop in a
component, set `localRoot` to that directory and `remoteRoot` to `/`. Breakpoints bind without
them.

`hostCommand` and `hostArgs` run any other host, or replace the command or the arguments of a
built-in host. In `hostArgs`, `${component}`, `${program}`, `${workingDirectory}`, `${httpAddress}`,
`${debugTransport}` and `${debugPort}` are replaced, and so are `${debugEnvArgs}` and
`${programArgs}`, using `hostEnvFlag` as the option that sets a guest variable. If `hostEnvFlag`
isn't set, or `hostArgs` has no `${debugEnvArgs}` argument, the debug variables are set in the
host's own environment instead. The host must pass them to the guest, and let the guest connect to
the debug port on 127.0.0.1, as wasmtime's `-Sinherit-network=y` does.

## Debugging with Spin

Spin runs as a host with `hostCommand` and `hostArgs`. This configuration builds a Spin
application with the manifest's `debug` profile, and serves it on 127.0.0.1:3000:

```jsonc
{
  "type": "starling",
  "request": "launch",
  "name": "StarlingMonkey: Spin",
  "hostCommand": "spin",
  "hostArgs": ["up", "--build", "--profile", "debug", "--listen", "${httpAddress}", "${debugEnvArgs}"],
  "hostEnvFlag": "-e",
  "httpAddress": "127.0.0.1:3000",
  "env": { "SPIN_VARIABLE_STARLING_DEBUG_HOST": "tcp://127.0.0.1:*" }
}
```

`-e` passes `STARLING_DEBUG` to every component of the application. A component connects to the
debugger only if it was built with `starling-componentize --debug`, and if its
`allowed_outbound_hosts` allow `tcp://127.0.0.1:<debugPort>`. The configuration sets the
application variable `starling_debug_host` to `tcp://127.0.0.1:*` in Spin's environment, for a
manifest such as this one:

```toml
[variables]
starling_debug_host = { default = "" }

[component.app]
source = "dist/app.wasm"
allowed_outbound_hosts = ["{{ starling_debug_host }}"]

[component.app.build]
command = "npm run build"

[component.app.profile.debug.build]
command = "npm run build -- --debug"
```

`spin up` without the variable leaves the entry empty, and Spin refuses the debug connection. A
component that is denied the connection prints `debugger: no client at 127.0.0.1:<port>
(ErrorCode::AccessDenied), running without debugging` to the host's output, and runs without
debugging. Without `--build` and `--profile`, the configuration runs the components that are
already built.

## Attaching

`port` attaches to a debuggee started with `--debug=listen:<port>`. Start it with `,wait`, so the
script waits for the session before it runs:

```sh
wasmtime run -Shttp=y,inherit-network=y --dir .::/ starling.wasm --debug=listen:9229,wait /main.js
```

```jsonc
{ "type": "starling", "request": "attach", "name": "StarlingMonkey: attach to 9229", "port": 9229 }
```

`listen` waits for debuggees started with `--debug=connect:127.0.0.1:<listen>`, or components
started with `STARLING_DEBUG=connect:127.0.0.1:<listen>`, for example in a host that you start
yourself. A debuggee started with `connect` waits until its session is configured, so it needs no
`,wait`. Each debuggee gets a session of its own:

```jsonc
{ "type": "starling", "request": "attach", "name": "StarlingMonkey: wait for debuggees on 9230", "listen": 9230 }
```

The connection is unauthenticated plain TCP. Any process that reaches the `listen` address can
start a debug session in VS Code. The extension accepts only DAP framing from it, and drops
requests that a debuggee sends. Keep `address` on a loopback address, the default, unless
everyone on the network is trusted.

## Native runtime

A launch configuration that sets `program` and neither `wasmHost` nor `hostCommand` runs the script
in the native `starlingmonkey` binary. `just build` in a StarlingMonkey clone builds
`target/debug/starlingmonkey`, and `just build-release` builds `target/release/starlingmonkey`.
The runtime is the first of these:

- `runtimeExecutable` in the launch configuration.
- The environment variable `STARLINGMONKEY` of VS Code, if it isn't empty.
- `starlingmonkey`.

A path is resolved against `cwd`, and a bare name is looked up on `PATH`. If the runtime doesn't
exist, the launch fails with an error that names where it was set.

```jsonc
{
  "version": "0.2.0",
  "configurations": [
    { "type": "starling", "request": "launch", "name": "StarlingMonkey: native runtime", "program": "${file}" },
    {
      "type": "starling",
      "request": "launch",
      "name": "StarlingMonkey: native server",
      "program": "${workspaceFolder}/server.js",
      "runtimeArgs": ["--serve", "8080"],
      "runtimeExecutable": "/path/to/StarlingMonkey/target/debug/starlingmonkey"
    }
  ]
}
```

## Stopping and restarting

Stop in the host's session, or in any instance's session, stops the host, which ends the sessions
of all its instances. The host's whole process group receives `SIGTERM`, and `SIGKILL` if it still
runs 3 seconds later. Restart stops the host, waits until it has exited, and starts it again. Stop
in a `listen` session closes the connections of all its debuggees. When VS Code closes or reloads
the window, the hosts that the extension started are stopped.

The debug console of the host's session shows the host's command line, the host's stdout and
stderr, and the extension's notices. Each instance's session shows that instance's console
output.

## Configuration reference

| Attribute | Request | Description |
|---|---|---|
| `program` | launch | The script to run. Under `wasmHost`, its path inside the guest. Leave it out for a component built with `--debug` or a snapshot. |
| `runtimeExecutable` | launch | The `starlingmonkey` binary for native runs, which replaces the environment variable `STARLINGMONKEY`. A relative path is resolved against `cwd`, and a bare name is looked up on `PATH`. |
| `runtimeArgs` | launch | StarlingMonkey options passed before `program`, one per element. |
| `cwd` | launch | The working directory of the runtime or the host, resolved against the workspace folder. Defaults to the workspace folder. |
| `env` | launch | Environment variables added to the environment of the runtime or the host process. The guest of a WebAssembly host doesn't see them. |
| `wasmHost` | launch | `wasmtime` or `wasmtime-serve`: the WebAssembly host that runs `component`. |
| `component` | launch | The component to debug, resolved against `cwd`. If `program` is set, it defaults to the environment variable `STARLING_RUNTIME`. |
| `hostCommand` | launch | The host executable, which replaces the one of `wasmHost`. Without `wasmHost`, it needs `hostArgs`. |
| `hostArgs` | launch | The host's arguments, which replace the built-in ones. |
| `hostEnvFlag` | launch | The host option that sets a guest environment variable, such as `--env`. |
| `httpAddress` | launch | The address on which the host accepts HTTP requests, which replaces `${httpAddress}` in its arguments. Defaults to 127.0.0.1:8080 for `wasmtime-serve`. |
| `debugPort` | launch | The loopback port on which debuggees connect. Defaults to a free port. |
| `port` | attach | Connect to a debuggee started with `--debug=listen:<port>`. |
| `listen` | attach | Wait for debuggees started with `--debug=connect:127.0.0.1:<listen>`. |
| `address` | attach | The address of the debuggee with `port`, or the address to listen on with `listen`. Defaults to 127.0.0.1. |
| `stopOnEntry` | both | Pause at the first line of the entry script, in each debuggee. |
| `sourceMaps` | both | Debug scripts with source maps in their original sources. Defaults to `true`. If `false`, breakpoints, stack frames and steps use the generated scripts. |
| `localRoot` | both | Client paths under this directory map to `remoteRoot`. |
| `remoteRoot` | both | Script paths under this directory map to `localRoot`. Script paths are canonical: on macOS, `/private/tmp/app` rather than `/tmp/app`. |
| `trace` | both | Log the protocol messages to the "StarlingMonkey Debug" output channel. |

Without `localRoot` and `remoteRoot`, a client path and a script path match when one ends with the
other at a path segment boundary. The StarlingMonkey README describes what the debugger supports.

## Windows

Windows is untested. StarlingMonkey's CI builds and tests on Linux only. On Windows, Stop ends
only the host process itself, not the processes that the host started.
