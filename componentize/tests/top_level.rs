// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! What the main module's top level may do before the component is wizened: the world of
//! `fixtures/top_level.wit`, with the guest in `fixtures/top_level/` and inline guests.

mod shared;

use {
    std::{
        path::{Path, PathBuf},
        time::Duration,
    },
    tokio::sync::OnceCell,
    wasmtime::{component::Component, Engine, Store},
    wasmtime_wasi::WasiCtxBuilder,
};

wasmtime::component::bindgen!({
    path: "tests/fixtures/top_level.wit",
    world: "top-level",
    exports: { default: async },
});

static ENGINE: std::sync::LazyLock<Engine> = std::sync::LazyLock::new(shared::engine);

/// The directory the guest's relative imports resolve against.
fn base_directory() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/top_level")
}

/// Componentize `js` against the world with `options`, and [`base_directory`] as the base
/// directory.
///
/// Every case builds the same world, so the componentizer compiles the same instrumented
/// component for each, and wasmtime's cache holds the compilation only once the first build
/// wrote it. The first build runs alone, so the cases that start together don't each compile
/// it with a cold cache.
async fn build_with(
    js: impl Into<componentize::JsSource<'_>>,
    options: componentize::ComponentizeOptions<'_>,
) -> anyhow::Result<componentize::Componentized> {
    let base_directory = base_directory();
    let options = componentize::ComponentizeOptions {
        base_directory: Some(&base_directory),
        ..options
    };
    static WARM: OnceCell<()> = OnceCell::const_new();
    WARM.get_or_init(|| async {
        // A failure is reported by the cases themselves.
        let _ = shared::componentize_with(
            componentize::Wit::String(WIT),
            Some("top-level"),
            "export const greeting = () => '';",
            &options,
        )
        .await;
    })
    .await;
    shared::componentize_with(
        componentize::Wit::String(WIT),
        Some("top-level"),
        js,
        &options,
    )
    .await
}

const WIT: &str = include_str!("fixtures/top_level.wit");

async fn build(js: impl Into<componentize::JsSource<'_>>) -> anyhow::Result<Vec<u8>> {
    Ok(build_with(js, Default::default()).await?.component)
}

/// An instance of `component` in a fresh store.
async fn instantiate(component: &[u8]) -> anyhow::Result<(Store<shared::Ctx>, TopLevel)> {
    instantiate_in(shared::store(&ENGINE), component).await
}

/// Like [`instantiate`], but in `store`.
async fn instantiate_in(
    mut store: Store<shared::Ctx>,
    component: &[u8],
) -> anyhow::Result<(Store<shared::Ctx>, TopLevel)> {
    let component = Component::new(&ENGINE, component)?;
    let linker = shared::linker(&ENGINE, &component, &[], |_| Ok(()));
    let instance = TopLevelPre::new(linker.instantiate_pre(&component)?)?
        .instantiate_async(&mut store)
        .await?;
    Ok((store, instance))
}

/// The guest's static, JSON and dynamic imports and the value for which its
/// top-level `await` waited on a timer are all in the snapshot, and its `const` export
/// is initialized.
#[tokio::test]
async fn imports_and_top_level_await_are_wizened() -> anyhow::Result<()> {
    let component = build(include_str!("fixtures/top_level/main.js")).await?;
    let (mut store, instance) = instantiate(&component).await?;
    let greeting = instance.call_greeting(&mut store).await?;
    assert_eq!(
        greeting,
        "hello from a relative import and a dynamic import after a timer!"
    );
    Ok(())
}

/// A relative import of a module that does not exist fails componentization,
/// naming the specifier.
#[tokio::test]
async fn missing_relative_import_fails_componentization() {
    let err =
        build("import { name } from './lib/missing.js';\nexport const greeting = () => name;")
            .await
            .expect_err("a guest importing a missing module must not componentize");
    let message = format!("{err:#}");
    assert!(
        message.contains("Cannot find module './lib/missing.js'"),
        "{message}"
    );
}

/// A main module named by the host path of a file in the base directory is
/// compiled under that file's path relative to the base directory, so its stack
/// traces show no host path.
#[tokio::test]
async fn main_module_is_named_by_its_path_in_the_base_directory() {
    let host_path = base_directory().join("main.js");
    let err = build(componentize::JsSource {
        name: host_path.to_str().expect("a UTF-8 fixture path"),
        text: "throw new Error(`stack: ${new Error().stack}`);",
    })
    .await
    .expect_err("a guest whose top level throws must not componentize");
    let message = format!("{err:#}");
    assert!(message.contains("stack: @/main.js:1:"), "{message}");
    let base = base_directory();
    assert!(
        !message.contains(base.to_str().expect("a UTF-8 fixture path")),
        "{message}"
    );
}

/// A top-level `await` that rejects after a timer fails componentization with
/// the rejection's message.
#[tokio::test]
async fn top_level_rejection_after_a_timer_fails_componentization() {
    let err = build(
        "await new Promise((resolve) => setTimeout(resolve, 5));\n\
         throw new Error('configuration failed');",
    )
    .await
    .expect_err("a guest whose top level rejects must not componentize");
    let message = format!("{err:#}");
    assert!(
        message.contains("main module threw during evaluation: configuration failed"),
        "{message}"
    );
}

/// A top-level call of an export that throws synchronously fails
/// componentization with the exception's message.
#[tokio::test]
async fn top_level_call_of_a_throwing_export_fails_componentization() {
    let err = build(
        "export function greeting() { throw new Error('greeting failed'); }\n\
         greeting();",
    )
    .await
    .expect_err("a guest whose top level throws must not componentize");
    let message = format!("{err:#}");
    assert!(
        message.contains("main module threw during evaluation: greeting failed"),
        "{message}"
    );
}

/// A top-level `await` on a promise that never settles fails componentization
/// once the event loop has no work left.
#[tokio::test]
async fn unsettled_top_level_await_fails_componentization() {
    let err = build("await new Promise(() => {});\nexport const greeting = () => '';")
        .await
        .expect_err("a guest whose top level never finishes must not componentize");
    let message = format!("{err:#}");
    assert!(
        message.contains("the application's top-level `await` never settled"),
        "{message}"
    );
}

/// Work the top level leaves pending once it has finished fails componentization
/// with a message listing each piece of work and the stack that created it. The
/// timers it leaves pending are not listed, since the snapshot holds them.
#[tokio::test]
async fn pending_work_fails_componentization_naming_its_origin() {
    if shared::needs_wasip3() {
        return;
    }
    let text = "function listen() {\n\
                  const { port1, port2 } = new MessageChannel();\n\
                  port1.onmessage = () => {};\n\
                  return [port1, port2];\n\
                }\n\
                globalThis.ports = listen();\n\
                setInterval(() => {}, 1000);\n\
                setTimeout(() => {}, 50);\n\
                export const greeting = () => '';";
    // With Node.js compatibility, a port with a `message` listener keeps the
    // event loop alive.
    let options = componentize::ComponentizeOptions {
        node_compat: true,
        ..Default::default()
    };
    let err = build_with(
        componentize::JsSource {
            name: "pending.js",
            text,
        },
        options,
    )
    .await
    .err()
    .expect("a guest that leaves work pending must not componentize");
    let message = format!("{err:#}");
    assert!(
        message.contains("finished evaluating with asynchronous work still pending"),
        "{message}"
    );
    assert!(
        message.contains(
            "a queued `MessagePort` task, created at:\n      \
             listen@pending.js:3:"
        ),
        "the port and its stack are listed: {message}"
    );
    assert!(!message.contains("timer"), "{message}");
}

/// A top-level call of an import fails componentization, naming the import.
#[tokio::test]
async fn top_level_import_call_fails_componentization() {
    let err = build(
        "import { logEvent } from 'external';\n\
         logEvent('started');\n\
         export const greeting = () => '';",
    )
    .await
    .expect_err("a guest calling an import at top level must not componentize");
    let message = format!("{err:#}");
    assert!(
        message.contains(
            "the import `logEvent` was called while the application initializes, before the \
             component is wizened"
        ),
        "{message}"
    );
}

/// What the top level prints while it initializes is returned with the
/// component, and reading `location` without an init location throws. Timers
/// the top level leaves pending don't fail componentization. `performance.now()`
/// in an export of a resumed instance continues past the reading taken by the
/// top level before the snapshot, though the resumed instance's host clock
/// starts over at zero.
#[tokio::test]
async fn init_output_is_returned_location_throws_and_the_clock_continues() -> anyhow::Result<()> {
    let componentized = build_with(
        "let href;\n\
         try { href = location.href; } catch (e) { href = e.name; }\n\
         console.log(`location: ${href}`);\n\
         console.error('warned at init');\n\
         await new Promise((resolve) => setTimeout(resolve, 50));\n\
         const atInit = performance.now();\n\
         setInterval(() => {}, 1000);\n\
         setTimeout(() => {}, 50);\n\
         export const greeting = () => String(performance.now() - atInit);",
        Default::default(),
    )
    .await?;
    assert_eq!(
        componentized.init_output,
        "location: TypeError\nError: warned at init\n"
    );
    let (mut store, instance) = instantiate(&componentized.component).await?;
    let first: f64 = instance.call_greeting(&mut store).await?.parse()?;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let second: f64 = instance.call_greeting(&mut store).await?.parse()?;
    assert!(
        first >= 0.0,
        "the clock went back past the snapshot: {first}"
    );
    assert!(second - first >= 40.0, "{first} then {second}");
    Ok(())
}

/// Instances of a component whose top level called `Math.random` get different values from it.
#[tokio::test]
async fn math_random_differs_between_instances() -> anyhow::Result<()> {
    let component =
        build("Math.random();\nexport const greeting = () => String(Math.random());").await?;
    let (mut store, instance) = instantiate(&component).await?;
    let first = instance.call_greeting(&mut store).await?;
    let (mut store, instance) = instantiate(&component).await?;
    assert_ne!(first, instance.call_greeting(&mut store).await?);
    Ok(())
}

/// An instance uses the time zone of its own `TZ` environment variable, even if the top level of the
/// application used a `Date`. A runtime built without `Intl` always uses UTC.
#[tokio::test]
async fn the_time_zone_is_that_of_the_instance() -> anyhow::Result<()> {
    let component = build(
        "const hour = () => new Date(1.7e12).getHours();\nhour();\n\
         export const greeting = () =>\n\
           typeof Intl === 'undefined'\n\
             ? `without Intl: ${hour()}`\n\
             : `${hour()} ${new Intl.DateTimeFormat('en').resolvedOptions().timeZone}`;",
    )
    .await?;
    for (zone, expected) in [
        ("Asia/Tokyo", "7 Asia/Tokyo"),
        ("America/New_York", "17 America/New_York"),
    ] {
        let wasi = shared::Wasi::from_builder(WasiCtxBuilder::new().env("TZ", zone));
        let store = Store::new(&ENGINE, shared::Ctx { wasi });
        let (mut store, instance) = instantiate_in(store, &component).await?;
        let greeting = instance.call_greeting(&mut store).await?;
        assert!(
            greeting == expected || greeting == "without Intl: 22",
            "{zone}: {greeting}"
        );
    }
    Ok(())
}

/// A module importing the main module's file gets the main module itself, so
/// the main module's top level runs once.
#[tokio::test]
async fn importing_the_main_module_gets_the_main_module() -> anyhow::Result<()> {
    let path = base_directory().join("entry.js");
    let text = std::fs::read_to_string(&path)?;
    let name = path.display().to_string();
    let component = build(componentize::JsSource {
        name: &name,
        text: &text,
    })
    .await?;
    let (mut store, instance) = instantiate(&component).await?;
    assert_eq!(instance.call_greeting(&mut store).await?, "1 object");
    Ok(())
}

/// The top level reads the location it is given as `globalThis.location`.
#[tokio::test]
async fn top_level_reads_the_init_location() -> anyhow::Result<()> {
    const MAIN: &str = "const href = location.href;\nexport const greeting = () => href;";
    let options = componentize::ComponentizeOptions {
        init_location: Some("http://example.localhost/app/"),
        ..Default::default()
    };
    let componentized = build_with(MAIN, options).await?;
    let (mut store, instance) = instantiate(&componentized.component).await?;
    assert_eq!(
        instance.call_greeting(&mut store).await?,
        "http://example.localhost/app/"
    );
    Ok(())
}

/// With `node_compat`, the top level can use the `node:` builtin modules, the `process` global
/// and `require`, and what it computes is in the snapshot. It reads the init environment's
/// variables and writes to its read-write directories, and what it wrote stays in the host
/// directory. Without `node_compat`, `node:` modules don't resolve.
#[tokio::test]
async fn node_compat_enables_node_builtins() -> anyhow::Result<()> {
    if shared::needs_wasip3() {
        return Ok(());
    }
    const MAIN: &str = "\
        import path from 'node:path';\n\
        import { createRequire } from 'node:module';\n\
        import { writeFileSync, readFileSync } from 'node:fs';\n\
        const require = createRequire(import.meta.url);\n\
        const value = require('./lib/value.cjs').value;\n\
        writeFileSync(`${process.env.DATA_DIR}/written.txt`, process.env.GREETING);\n\
        const read = readFileSync(`${process.env.DATA_DIR}/written.txt`, 'utf8');\n\
        const summary = `${path.join('a', 'b')} ${typeof process.nextTick} ${value} ${read}`;\n\
        export const greeting = () => summary;";
    // Named by its path in the base directory, so the main module is that file's module and has
    // an `import.meta.url` to `createRequire` from.
    let name = base_directory().join("main.js").display().to_string();
    let host = std::env::temp_dir().join(format!("starling-init-dir-{}", std::process::id()));
    std::fs::create_dir_all(&host)?;
    let init_env = [
        ("DATA_DIR".to_string(), "/data".to_string()),
        ("GREETING".to_string(), "hello from init".to_string()),
    ];
    let init_dirs = [(host.clone(), "/data".to_string())];
    let build = |node_compat| {
        let options = componentize::ComponentizeOptions {
            node_compat,
            init_env: &init_env,
            init_dirs: &init_dirs,
            ..Default::default()
        };
        build_with(
            componentize::JsSource {
                name: &name,
                text: MAIN,
            },
            options,
        )
    };
    let error = build(false)
        .await
        .err()
        .expect("without node_compat, node:path must not resolve");
    assert!(
        format!("{error:#}").contains("No such built-in module: node:path"),
        "{error:#}"
    );

    let componentized = build(true).await;
    let written = std::fs::read_to_string(host.join("written.txt"));
    std::fs::remove_dir_all(&host)?;
    let componentized = componentized?;
    assert_eq!(written?, "hello from init");
    let (mut store, instance) = instantiate(&componentized.component).await?;
    assert_eq!(
        instance.call_greeting(&mut store).await?,
        "a/b function commonjs hello from init"
    );
    Ok(())
}

/// With `node_compat`, a component that doesn't export `wasi:http/handler` fails to build when its
/// top level calls `http.Server.listen()`, since nothing would serve the server's requests.
#[tokio::test]
async fn node_compat_listen_needs_an_http_handler() {
    if shared::needs_wasip3() {
        return;
    }
    const MAIN: &str = "\
        import http from 'node:http';\n\
        http.createServer(() => {}).listen(3000);\n\
        export const greeting = () => 'unreachable';";
    let name = base_directory().join("main.js").display().to_string();
    let options = componentize::ComponentizeOptions {
        node_compat: true,
        ..Default::default()
    };
    let error = build_with(
        componentize::JsSource {
            name: &name,
            text: MAIN,
        },
        options,
    )
    .await
    .err()
    .expect("listen() must fail without a wasi:http/handler export");
    let message = format!("{error:#}");
    assert!(
        message.contains("ERR_SERVE_MODE_REQUIRED")
            || message.contains("componentize it with --export-http"),
        "{message}"
    );
}

/// With `node_compat`, a CommonJS entry runs through the CommonJS loader, and the component exports
/// the properties of its `module.exports`.
#[tokio::test]
async fn node_compat_runs_commonjs_entries() -> anyhow::Result<()> {
    if shared::needs_wasip3() {
        return Ok(());
    }
    let path = base_directory().join("commonjs_main.cjs");
    let name = path.display().to_string();
    let options = componentize::ComponentizeOptions {
        node_compat: true,
        ..Default::default()
    };
    let componentized = build_with(
        componentize::JsSource {
            name: &name,
            text: include_str!("fixtures/top_level/commonjs_main.cjs"),
        },
        options,
    )
    .await?;
    let (mut store, instance) = instantiate(&componentized.component).await?;
    assert_eq!(instance.call_greeting(&mut store).await?, "a/b commonjs");
    Ok(())
}
