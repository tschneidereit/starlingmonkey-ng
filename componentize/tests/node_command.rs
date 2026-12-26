// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Components built with Node.js compatibility: the `process` lifecycle events and exit code of
//! commands, run through `wasi:cli/run.run()`, and blocking host I/O and embedded files in an
//! application's own `wasi:http/handler`. Node.js compatibility needs a runtime built for WASIp3.

mod shared;

use {
    bytes::Bytes,
    wasmtime::{component::Component, Engine, Store},
    wasmtime_wasi::{
        p2::pipe::{MemoryInputPipe, MemoryOutputPipe},
        WasiCtxBuilder, WasiCtxView, WasiView,
    },
};

static ENGINE: std::sync::LazyLock<Engine> = std::sync::LazyLock::new(shared::engine);

/// The host store data: WASI with captured stdout.
struct Ctx {
    wasi: shared::Wasi,
    stdout: MemoryOutputPipe,
}

impl WasiView for Ctx {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        self.wasi.view()
    }
}

/// Componentize `js` with Node.js compatibility against `world` of `wit`, and compile it.
async fn componentize_node(
    wit: &str,
    world: &str,
    js: &str,
    allow_blocking_host_io: bool,
) -> Component {
    let options = componentize::ComponentizeOptions {
        node_compat: true,
        allow_blocking_host_io,
        ..Default::default()
    };
    let built =
        shared::componentize_with(componentize::Wit::String(wit), Some(world), js, &options)
            .await
            .unwrap_or_else(|error| panic!("componentizing the `{world}` world: {error:#}"));
    Component::new(&ENGINE, &built.component).expect("compiling the component")
}

/// Run the command `js`. Returns its result, or the error it ended the instance with, and its
/// stdout.
async fn run_command(js: &str) -> (anyhow::Result<Result<(), ()>>, String) {
    let wit = include_str!("fixtures/cli_run.wit");
    let component = componentize_node(wit, "command", js, false).await;
    let stdout = MemoryOutputPipe::new(64 * 1024);
    let wasi = shared::Wasi::from_builder(
        WasiCtxBuilder::new()
            .stdin(MemoryInputPipe::new(Bytes::new()))
            .stdout(stdout.clone())
            .inherit_stderr(),
    );
    let mut store = Store::new(&ENGINE, Ctx { wasi, stdout });
    let linker = shared::linker(&ENGINE, &component, &[], |_| Ok(()));
    let result = shared::call_cli_run(&mut store, &component, &linker).await;
    let stdout = shared::pipe_text(&store.data().stdout);
    (result, stdout)
}

/// Once a command's `run` has settled, `process` emits `beforeExit`, again after the async work a
/// listener started, and then `exit`.
#[tokio::test]
async fn a_command_emits_before_exit_and_exit() {
    if shared::needs_wasip3() {
        return;
    }
    let (result, stdout) = run_command(
        "import { readFile } from 'node:fs/promises';\n\
         let rounds = 0;\n\
         process.on('beforeExit', (code) => {\n\
           console.log('beforeExit', code);\n\
           if (rounds++ === 0) readFile('/missing').catch(() => console.log('read'));\n\
         });\n\
         process.on('exit', (code) => console.log('exit', code));\n\
         export async function run() { console.log('run'); }",
    )
    .await;
    assert_eq!(result.expect("the command returns"), Ok(()), "{stdout}");
    assert_eq!(stdout, "run\nbeforeExit 0\nread\nbeforeExit 0\nexit 0\n");
}

/// A command ends with the `process.exitCode` its `run` set.
#[tokio::test]
async fn a_command_exits_with_the_process_exit_code() {
    if shared::needs_wasip3() {
        return;
    }
    let (result, stdout) = run_command(
        "process.on('exit', (code) => console.log('exit', code));\n\
         export async function run() { process.exitCode = 3; }",
    )
    .await;
    let error = result.expect_err("a non-zero exit code ends the instance");
    let message = format!("{error:#}");
    assert!(message.contains("exit status 3"), "{message}");
    assert_eq!(stdout, "exit 3\n");
}

/// A request to an application's own `wasi:http/handler` can't block on host I/O, unless the
/// component was built with `allow_blocking_host_io`.
#[tokio::test]
async fn a_raw_handler_cannot_block_on_host_io_by_default() -> anyhow::Result<()> {
    if shared::needs_wasip3() {
        return Ok(());
    }
    let js = "import { readFileSync } from 'node:fs';\n\
              export async function handle() {\n\
                try {\n\
                  readFileSync('/missing');\n\
                } catch (error) {\n\
                  return new Response(error.code);\n\
                }\n\
              }";
    for allow in [false, true] {
        let wit = include_str!("fixtures/serve.wit");
        let component = componentize_node(wit, "serve", js, allow).await;
        let mut store = shared::http_store(&ENGINE, "");
        let linker = shared::http_linker(&ENGINE, &component);
        let service = shared::HttpService::instantiate(&mut store, &component, &linker).await?;
        let (status, code) = shared::serve_on(&mut store, &service, "GET", "/", "")
            .await?
            .map_err(|code| anyhow::anyhow!("handler errored: {code}"))?;
        assert_eq!(status, 200, "{code}");
        assert_eq!(code == "ERR_BLOCKING_NOT_ALLOWED", !allow, "{code}");
    }
    Ok(())
}

/// The files that [`embedded_files_need_no_host`] embeds, except for the last one.
const FILES: [(&str, &str); 8] = [
    ("dist/data.json", r#"{ "value": "json" }"#),
    (
        "dist/page.js",
        "module.exports = require('./data.json').value + require('dep');",
    ),
    (
        "dist/module.mjs",
        "import { value } from './value.mjs'; export default value;",
    ),
    ("dist/value.mjs", "export const value = 'esm';"),
    ("dist/node_modules/dep/index.js", "module.exports = '+dep';"),
    ("dist/node_modules/dep/package.json", "{}"),
    ("dist/imports-host.mjs", "import '../host.mjs';"),
    ("host.mjs", ""),
];

/// The handler of [`embedded_files_need_no_host`]. Each check runs while a request is served, and the
/// modules are named by computed specifiers, so nothing loads them earlier.
const EMBEDDED_HANDLER: &str = r#"
import fs from 'node:fs';
import { createRequire } from 'node:module';
import { pipeline } from 'node:stream/promises';

const require = createRequire('/dist/entry.js');
const name = (file) => './' + file;
const code = (run) => { try { return run() ?? 'done'; } catch (error) { return error.code; } };
const codeOf = async (run) => { try { return (await run()) ?? 'done'; } catch (error) { return error.code; } };

const checks = {
  require: () => require(name('page.js')),
  requireEsm: () => require(name('module.mjs')).default,
  requireImportsHost: () => code(() => require(name('imports-host.mjs'))),
  requireMissing: () => code(() => require(name('absent'))),
  import: async () => (await import('/dist/' + 'module.mjs')).default,
  readFileSync: () => fs.readFileSync('/dist/value.mjs', 'utf8').length,
  readFile: async () => (await fs.promises.readFile('/dist/value.mjs')).length,
  readHost: () => code(() => fs.readFileSync('/host.mjs')),
  readDirectory: () => code(() => fs.readFileSync('/dist')),
  exists: () => [fs.existsSync('/dist/data.json'), fs.existsSync('/dist/absent')].join(),
  stat: () => [fs.statSync('/dist').isDirectory(), fs.statSync('/dist/value.mjs').size].join(),
  statMissing: () => code(() => fs.statSync('/dist/absent')),
  statNoThrow: () => String(fs.statSync('/dist/absent', { throwIfNoEntry: false })),
  readdir: () => fs.readdirSync('/dist/node_modules', { recursive: true }).join(),
  opendir: () => { const dir = fs.opendirSync('/dist/node_modules'); return dir.readSync().name; },
  realpath: () => fs.realpathSync('/dist/node_modules/../data.json'),
  descriptor: () => {
    const fd = fs.openSync('/dist/value.mjs');
    const bytes = Buffer.alloc(6);
    const read = [fs.readSync(fd, bytes), bytes.toString(), fs.fstatSync(fd).size, fs.readFileSync(fd).length];
    fs.closeSync(fd);
    return read.join();
  },
  stream: async () => {
    let text = '';
    await pipeline(fs.createReadStream('/dist/value.mjs', { start: 7, end: 11 }), async (chunks) => {
      for await (const chunk of chunks) text += chunk;
    });
    return text;
  },
  handle: async () => {
    const handle = await fs.promises.open('/dist/value.mjs');
    const text = await handle.readFile('utf8');
    await handle.close();
    return text.length;
  },
  write: () => code(() => fs.writeFileSync('/dist/new', '')),
  writePromise: () => codeOf(() => fs.promises.writeFile('/dist/value.mjs', '')),
  writeStream: () => codeOf(() => pipeline(['x'], fs.createWriteStream('/dist/new'))),
  writeDescriptor: () => { const fd = fs.openSync('/dist/value.mjs'); return code(() => fs.writeSync(fd, 'x')); },
  unlink: () => code(() => fs.unlinkSync('/dist/value.mjs')),
  unlinkMissing: () => code(() => fs.unlinkSync('/dist/absent')),
  remove: () => code(() => fs.rmSync('/dist/absent', { force: true })),
  rename: () => code(() => fs.renameSync('/host.mjs', '/dist/new')),
  mkdir: () => code(() => fs.mkdirSync('/dist')),
  mkdirRecursive: () => code(() => fs.mkdirSync('/dist/node_modules/dep', { recursive: true })),
  access: () => [code(() => fs.accessSync('/dist')), code(() => fs.accessSync('/dist', fs.constants.W_OK))].join(),
  ino: () => fs.statSync('/dist/value.mjs').ino !== fs.statSync('/dist/data.json').ino,
  root: () => [fs.statSync('/').isDirectory(), fs.readdirSync('/')].join(),
  writeRoot: () => codeOf(() => fs.promises.writeFile('/new', '')),
};

export async function handle() {
  const results = [];
  for (const [check, run] of Object.entries(checks)) {
    results.push(`${check}: ${await run()}`);
  }
  return new Response(results.join('\n'));
}
"#;

/// The results that [`EMBEDDED_HANDLER`] responds with.
const EMBEDDED_RESULTS: &str = "\
require: json+dep
requireEsm: esm
requireImportsHost: ERR_BLOCKING_NOT_ALLOWED
requireMissing: MODULE_NOT_FOUND
import: esm
readFileSync: 27
readFile: 27
readHost: ERR_BLOCKING_NOT_ALLOWED
readDirectory: EISDIR
exists: true,false
stat: true,27
statMissing: ENOENT
statNoThrow: undefined
readdir: dep,dep/index.js,dep/package.json
opendir: dep
realpath: /dist/data.json
descriptor: 6,export,27,21
stream: const
handle: 27
write: EROFS
writePromise: EROFS
writeStream: EROFS
writeDescriptor: EBADF
unlink: EROFS
unlinkMissing: ENOENT
remove: done
rename: EROFS
mkdir: EEXIST
mkdirRecursive: done
access: done,EROFS
ino: true
root: true,dist
writeRoot: EROFS";

/// A component reads its embedded files from memory while it serves a request, from a host that grants
/// it no directories. The files are read-only, a file that isn't embedded still can't be read, and the
/// root directory lists the embedded directory.
#[tokio::test]
async fn embedded_files_need_no_host() -> anyhow::Result<()> {
    if shared::needs_wasip3() {
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    for (path, content) in FILES {
        let path = dir.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap())?;
        std::fs::write(path, content)?;
    }
    let embed = [dir.path().join("dist")];
    let options = componentize::ComponentizeOptions {
        node_compat: true,
        base_directory: Some(dir.path()),
        embed: &embed,
        ..Default::default()
    };
    let wit = componentize::Wit::String(include_str!("fixtures/serve.wit"));
    let built = shared::componentize_with(wit, Some("serve"), EMBEDDED_HANDLER, &options).await?;
    let component = Component::new(&ENGINE, &built.component).expect("compiling the component");
    let mut store = shared::http_store(&ENGINE, "");
    let linker = shared::http_linker(&ENGINE, &component);
    let service = shared::HttpService::instantiate(&mut store, &component, &linker).await?;
    let (status, results) = shared::serve_on(&mut store, &service, "GET", "/", "")
        .await?
        .map_err(|code| anyhow::anyhow!("handler errored: {code}"))?;
    assert_eq!(status, 200, "{results}");
    assert_eq!(results, EMBEDDED_RESULTS);
    Ok(())
}

/// The snapshot holds the modules that string literals name in the modules that the top level loads: in
/// `import()` calls, in calls of a `require` that `createRequire` returned, and in `require`s of ES
/// modules. The host grants no directories, so other modules aren't found.
#[tokio::test]
async fn modules_named_by_literals_need_no_host() -> anyhow::Result<()> {
    if shared::needs_wasip3() {
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    for (path, content) in [
        (
            "lazy.mjs",
            "import dep, { conditional } from './dep.cjs'; export default `${dep()} ${conditional}`;",
        ),
        (
            "dep.cjs",
            "module.exports = () => require('./value.json').x + require('./esm.mjs').value;\n\
             if (globalThis.neverSet) module.exports.conditional = 1;",
        ),
        ("value.json", r#"{ "x": "json" }"#),
        ("esm.mjs", "export { value } from './inner.mjs';"),
        ("inner.mjs", "export const value = '+esm';"),
        ("created.cjs", "module.exports = 'created';"),
        ("computed.mjs", ""),
    ] {
        std::fs::write(dir.path().join(path), content)?;
    }
    let text = "import { createRequire } from 'node:module';
        const load = createRequire(import.meta.url);
        const name = 'computed';
        export async function handle() {
          const lazy = (await import('./lazy.mjs')).default;
          const computed = await import(`./${name}.mjs`).catch((error) => error.code);
          return new Response([lazy, load('./created.cjs'), computed].join());
        }";
    let main = dir.path().join("main.mjs");
    std::fs::write(&main, text)?;
    let js = componentize::JsSource {
        name: main.to_str().unwrap(),
        text,
    };
    let options = componentize::ComponentizeOptions {
        node_compat: true,
        base_directory: Some(dir.path()),
        ..Default::default()
    };
    let wit = componentize::Wit::String(include_str!("fixtures/serve.wit"));
    let built = shared::componentize_with(wit, Some("serve"), js, &options).await?;
    let component = Component::new(&ENGINE, &built.component).expect("compiling the component");
    let mut store = shared::http_store(&ENGINE, "");
    let linker = shared::http_linker(&ENGINE, &component);
    let service = shared::HttpService::instantiate(&mut store, &component, &linker).await?;
    let (status, results) = shared::serve_on(&mut store, &service, "GET", "/", "")
        .await?
        .map_err(|code| anyhow::anyhow!("handler errored: {code}"))?;
    assert_eq!(status, 200, "{results}");
    assert_eq!(results, "json+esm undefined,created,ERR_MODULE_NOT_FOUND");
    Ok(())
}

/// A path that doesn't exist, and one that the application's top level can't access, can't be embedded.
#[tokio::test]
async fn paths_outside_the_base_directory_cannot_be_embedded() {
    if shared::needs_wasip3() {
        return;
    }
    let base = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    for (path, expected) in [
        (
            other.path().to_path_buf(),
            "neither within the base directory",
        ),
        (base.path().join("absent"), "no such file or directory"),
    ] {
        let embed = [path];
        let options = componentize::ComponentizeOptions {
            node_compat: true,
            base_directory: Some(base.path()),
            embed: &embed,
            ..Default::default()
        };
        let wit = componentize::Wit::String(include_str!("fixtures/serve.wit"));
        let result = shared::componentize_with(
            wit,
            Some("serve"),
            "export async function handle() {}",
            &options,
        )
        .await;
        let error = result.err().expect("the path is refused").to_string();
        assert!(error.contains(expected), "{error}");
    }
}

/// Without `sockets`, the component doesn't import `wasi:sockets`, and connections and name lookups
/// fail as if the host denied them. With it, the component imports the interfaces.
#[tokio::test]
async fn sockets_are_imported_only_if_enabled() {
    if shared::needs_wasip3() {
        return;
    }
    let (result, stdout) = run_command(
        "import { lookup } from 'node:dns';\n\
         import { connect } from 'node:net';\n\
         import tls from 'node:tls';\n\
         const code = (start) =>\n\
           new Promise((resolve) => start((error) => resolve(error?.code)));\n\
         const failure = (socket) => code((done) => socket.on('error', done));\n\
         export async function run() {\n\
           console.log(await failure(connect(1, '127.0.0.1')));\n\
           console.log(await failure(tls.connect(1, '127.0.0.1')));\n\
           console.log(await code((done) => lookup('name.test', done)));\n\
         }",
    )
    .await;
    assert_eq!(result.expect("the command returns"), Ok(()), "{stdout}");
    assert_eq!(stdout, "EACCES\nEACCES\nEACCES\n");

    for sockets in [false, true] {
        let options = componentize::ComponentizeOptions {
            node_compat: true,
            sockets,
            ..Default::default()
        };
        let wit = componentize::Wit::String(include_str!("fixtures/serve.wit"));
        let built = shared::componentize_with(
            wit,
            Some("serve"),
            "export async function handle() {}",
            &options,
        )
        .await
        .unwrap();
        let (imports, _) = shared::surface(&built.component);
        let imported = imports.iter().any(|name| name.starts_with("wasi:sockets/"));
        assert_eq!(imported, sockets, "{imports:?}");
    }
}
