// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Source maps: which maps are used, what is reported for maps that can't be, and stepping and
//! pausing in code that a map doesn't map.

use std::path::Path;

use serde_json::{json, Value};
use serve_test_support::dap::Dap;
use serve_test_support::debuggee::write_script;
use serve_test_support::scenarios::{MATH_JS, MATH_MAPPINGS, MATH_TS};

use super::spawn_dap;

/// Write [`MATH_TS`] to `dir/src/math.ts` and [`MATH_JS`] to `dir/dist/main.js`, followed by a
/// `sourceMappingURL` comment with `url`. Returns the paths of both.
fn math(dir: &Path, url: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::create_dir_all(dir.join("dist")).unwrap();
    let original = write_script(dir, "src/math.ts", MATH_TS);
    let comment = format!("//# sourceMappingURL={url}");
    let mut lines = MATH_JS.to_vec();
    lines.push(&comment);
    (original, write_script(dir, "dist/main.js", &lines))
}

/// A source map of [`MATH_JS`] whose source is `src/math.ts`, for a map in `dir/dist`.
fn math_map() -> Value {
    json!({
        "version": 3,
        "sources": ["../src/math.ts"],
        "names": [],
        "mappings": MATH_MAPPINGS,
    })
}

/// Start a session on `script` with a breakpoint on line 6 of `original`, configure it, and return
/// it once it stopped there.
fn stopped_in_original(script: &Path, original: &Path) -> Dap {
    let mut dap = spawn_dap(script);
    dap.start(json!({}));
    dap.set_breakpoints(original, &[6]);
    dap.request("configurationDone", json!({}));
    dap.event("stopped");
    let trace = dap.request("stackTrace", json!({ "threadId": 1, "levels": 1 }));
    let frame = &trace["stackFrames"][0];
    assert_eq!(frame["line"], 6, "{trace}");
    assert_eq!(frame["source"]["name"], "math.ts", "{trace}");
    dap
}

#[test]
fn unusable_source_maps_are_reported_once_and_ignored() {
    let too_long = " ".repeat(64 * 1024 * 1024 + 1);
    for (url, file, reason) in [
        ("main.js.map", Some("{not json"), "JSON"),
        (
            "missing.js.map",
            None,
            "can't be read as UTF-8 text of at most 64 MiB",
        ),
        (
            "main.js.map",
            Some(too_long.as_str()),
            "can't be read as UTF-8 text of at most 64 MiB",
        ),
        (
            "http://example.com/main.js.map",
            None,
            "is not a data: URL, a file: URL or a path",
        ),
        (
            "data:application/json;base64,!!!",
            None,
            "the data: URL doesn't decode",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (original, script) = math(dir.path(), url);
        if let Some(text) = file {
            std::fs::write(dir.path().join("dist/main.js.map"), text).unwrap();
        }
        let mut dap = spawn_dap(&script);
        dap.start(json!({}));
        let set = dap.set_breakpoints(&original, &[6]);
        assert_eq!(set[0]["verified"], false, "{url}");
        dap.request("configurationDone", json!({}));
        let seen = dap.events_until("terminated");
        assert!(
            !seen.iter().any(|m| m["event"] == "stopped"),
            "{url}: {seen:?}"
        );
        let reports: Vec<&str> = seen
            .iter()
            .filter(|m| m["event"] == "output" && m["body"]["category"] == "console")
            .filter_map(|m| m["body"]["output"].as_str())
            .collect();
        assert_eq!(reports.len(), 1, "{url}: {reports:?}");
        let url_of_script = std::fs::canonicalize(&script).unwrap();
        let prefix = format!("Ignored the source map of {}: ", url_of_script.display());
        assert!(reports[0].starts_with(&prefix), "{url}: {}", reports[0]);
        assert!(reports[0].contains(reason), "{url}: {}", reports[0]);
    }
}

#[test]
fn file_urls_name_source_maps() {
    let dir = tempfile::tempdir().unwrap();
    let map = std::fs::canonicalize(dir.path())
        .unwrap()
        .join("dist/main.js.map");
    let (original, script) = math(dir.path(), &format!("file://{}", map.display()));
    std::fs::write(&map, math_map().to_string()).unwrap();
    let mut dap = stopped_in_original(&script, &original);
    dap.request("continue", json!({ "threadId": 1 }));
    dap.run_to_end();
}

#[test]
fn index_source_maps_with_sections_are_used() {
    let dir = tempfile::tempdir().unwrap();
    let (original, script) = math(dir.path(), "main.js.map");
    let map = json!({
        "version": 3,
        "sections": [{ "offset": { "line": 0, "column": 0 }, "map": math_map() }],
    });
    std::fs::write(dir.path().join("dist/main.js.map"), map.to_string()).unwrap();
    let mut dap = stopped_in_original(&script, &original);
    dap.request("continue", json!({ "threadId": 1 }));
    dap.run_to_end();
}

/// Generated code whose lines 1 to 3 and 9 map to lines 1 to 4 of [`UNMAPPED_TS`], and whose
/// function `unmapped` the map doesn't map.
const UNMAPPED_JS: &[&str] = &[
    "function mapped() {",
    "  return unmapped();",
    "}",
    "function unmapped() {",
    "  let n = 0;",
    "  for (let i = 0; i < 3; i++) n += i;",
    "  return n;",
    "}",
    "console.log(mapped());",
    "//# sourceMappingURL=main.js.map",
];

const UNMAPPED_TS: &[&str] = &[
    "function mapped() {",
    "  return unmapped();",
    "}",
    "console.log(mapped());",
];

/// Write [`UNMAPPED_TS`], [`UNMAPPED_JS`] with `body` replacing the body of `unmapped`, and their
/// map to `dir`. Returns the paths of the original and the generated file.
fn unmapped(dir: &Path, body: &[&str]) -> (std::path::PathBuf, std::path::PathBuf) {
    let original = write_script(dir, "main.ts", UNMAPPED_TS);
    let mut lines = UNMAPPED_JS.to_vec();
    lines.splice(4..7, body.iter().copied());
    let script = write_script(dir, "main.js", &lines);
    // The last mapped line is the second to last line, before the `sourceMappingURL` comment.
    let gap = ";".repeat(lines.len() - 4);
    let map = json!({
        "version": 3,
        "sources": ["main.ts"],
        "names": [],
        "mappings": format!("AAAA;AACA;AACA{gap}AACA"),
    });
    std::fs::write(dir.join("main.js.map"), map.to_string()).unwrap();
    (original, script)
}

#[test]
fn a_step_does_not_stop_in_code_that_the_source_map_does_not_map() {
    let dir = tempfile::tempdir().unwrap();
    let (original, script) = unmapped(dir.path(), &UNMAPPED_JS[4..7]);
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.set_breakpoints(&original, &[2]);
    dap.request("configurationDone", json!({}));
    dap.event("stopped");
    assert_eq!(dap.top_frame(), ("mapped".to_string(), 2));
    dap.request("stepIn", json!({ "threadId": 1 }));
    dap.event("stopped");
    let trace = dap.request("stackTrace", json!({ "threadId": 1, "levels": 1 }));
    let frame = &trace["stackFrames"][0];
    assert_eq!(frame["source"]["name"], "main.ts", "{trace}");
    assert_ne!(frame["name"], "unmapped", "{trace}");
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(dap.run_to_end().output, "3\n");
}

#[test]
fn a_pause_stops_in_code_that_the_source_map_does_not_map() {
    let dir = tempfile::tempdir().unwrap();
    let body = [
        "  let n = 0;",
        "  console.log('spinning');",
        "  while (true) n++;",
    ];
    let (_, script) = unmapped(dir.path(), &body);
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    dap.wait_for_output("spinning\n");
    dap.request("pause", json!({ "threadId": 1 }));
    assert_eq!(dap.event("stopped")["reason"], "pause");
    let trace = dap.request("stackTrace", json!({ "threadId": 1, "levels": 1 }));
    let frame = &trace["stackFrames"][0];
    assert_eq!(frame["name"], "unmapped", "{trace}");
    assert_eq!(frame["source"]["name"], "main.js", "{trace}");
    assert_eq!(frame["line"], 7, "{trace}");
    dap.request("terminate", json!({}));
    dap.event("terminated");
    assert!(dap.wait_for_exit().success());
}

/// Returns the `//# sourceMappingURL` comment of an inline source map of [`MATH_JS`] with the
/// original source `source`, and `content` as its text if given.
fn inline_map(source: &str, content: Option<&str>) -> String {
    let mut map = json!({
        "version": 3,
        "sources": [source],
        "names": [],
        "mappings": MATH_MAPPINGS,
    });
    if let Some(content) = content {
        map["sourcesContent"] = json!([content]);
    }
    let encoded: String = map
        .to_string()
        .bytes()
        .map(|byte| format!("%{byte:02X}"))
        .collect();
    format!("//# sourceMappingURL=data:application/json,{encoded}")
}

#[test]
fn breakpoints_set_by_the_url_or_reference_of_an_original_source_stop_there() {
    let text = MATH_TS.join("\n");
    let dir = tempfile::tempdir().unwrap();
    let comment = inline_map("webpack:///src/math.ts", Some(&text));
    let mut lines = MATH_JS.to_vec();
    lines.push(&comment);
    let script = write_script(dir.path(), "main.js", &lines);
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    let by_url = dap.set_breakpoints(Path::new("webpack:///src/math.ts"), &[6]);
    assert_eq!(by_url[0]["verified"], false, "{by_url:?}");
    dap.request("configurationDone", json!({}));
    let seen = dap.events_until("stopped");
    let bound = seen
        .iter()
        .find(|m| m["event"] == "breakpoint")
        .expect("a `breakpoint` event");
    assert_eq!(bound["body"]["breakpoint"]["verified"], true);
    let trace = dap.request("stackTrace", json!({ "threadId": 1, "levels": 1 }));
    let frame = &trace["stackFrames"][0];
    assert_eq!(frame["line"], 6, "{trace}");
    let source = frame["source"].clone();
    assert_eq!(source["name"], "math.ts", "{trace}");
    assert!(source.get("path").is_none(), "{trace}");
    dap.set_breakpoints(Path::new("webpack:///src/math.ts"), &[]);
    let by_reference = dap.request(
        "setBreakpoints",
        json!({ "source": source, "breakpoints": [{ "line": 2 }] }),
    );
    assert_eq!(
        by_reference["breakpoints"][0]["verified"], true,
        "{by_reference}"
    );
    dap.request("continue", json!({ "threadId": 1 }));
    dap.event("stopped");
    assert_eq!(dap.top_frame(), ("add".to_string(), 2));
    dap.request("continue", json!({ "threadId": 1 }));
    dap.run_to_end();
}

#[test]
fn an_original_source_without_its_text_fails_the_source_request_with_the_reason() {
    let dir = tempfile::tempdir().unwrap();
    let comment = inline_map("webpack:///src/math.ts", None);
    let mut lines = MATH_JS.to_vec();
    lines.insert(4, "  debugger;");
    lines.push(&comment);
    let script = write_script(dir.path(), "main.js", &lines);
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    dap.event("stopped");
    let trace = dap.request("stackTrace", json!({ "threadId": 1, "levels": 1 }));
    let reference = trace["stackFrames"][0]["source"]["sourceReference"].clone();
    let message = dap.failure("source", json!({ "sourceReference": reference }));
    assert_eq!(
        message,
        format!(
            "The source map of {} doesn't contain the text of webpack:///src/math.ts",
            std::fs::canonicalize(&script).unwrap().display()
        )
    );
    dap.request("continue", json!({ "threadId": 1 }));
    dap.run_to_end();
}
