// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Integration tests for embedded files. Files can be embedded once per process, so all checks are in
//! one test.

// This file contains nothing platform-specific, so skip it on wasm32.
#![cfg(unix)]

use std::path::Path;

use platform::embedded::{any, beside, contains, embed, locate, Beside, Content};

/// The canonical path that `path` leads to, `outside`, or the code of the error.
fn located(base: &Path, path: &str, follow: bool) -> String {
    match locate(&base.join(path), follow) {
        Some(Ok((canonical, _))) => {
            let relative = canonical.strip_prefix(base).unwrap();
            relative.display().to_string()
        }
        Some(Err(code)) => code.to_string(),
        None => "outside".to_string(),
    }
}

#[test]
fn embedded_files_are_found_without_the_host() {
    let temp = tempfile::tempdir().unwrap();
    let base = &temp.path().canonicalize().unwrap();
    let write = |path: &str| std::fs::write(base.join(path), path).unwrap();
    let link = |target: &str, path: &str| {
        std::os::unix::fs::symlink(target, base.join(path)).unwrap();
    };
    std::fs::create_dir_all(base.join("app/dist/pages")).unwrap();
    std::fs::create_dir(base.join("app/node_modules")).unwrap();
    for path in [
        "package.json",
        "host.txt",
        "app/dist/b.txt",
        "app/dist/a.txt",
        "app/one.txt",
    ] {
        write(path);
    }
    link("../a.txt", "app/dist/pages/file");
    link("..", "app/dist/pages/up");
    link("../../host.txt", "app/dist/host");
    link("loop", "app/dist/loop");
    link("missing", "app/dist/dangling");

    assert!(!any());
    assert!(embed(&[base.join("absent")]).is_err());
    embed(&[base.join("app/dist"), base.join("app/one.txt")]).unwrap();
    assert!(any());
    assert!(embed(&[base.join("host.txt")]).is_err());
    std::fs::remove_dir_all(base.join("app/dist")).unwrap();
    // The host has this file, and the embedded directory doesn't.
    std::fs::create_dir(base.join("app/dist")).unwrap();
    write("app/dist/late.txt");

    for (path, expected) in [
        ("app/dist", "app/dist"),
        ("app/dist/a.txt", "app/dist/a.txt"),
        ("app/one.txt", "app/one.txt"),
        ("app/dist/late.txt", "ENOENT"),
        ("app/dist/no/file", "ENOENT"),
        ("app/dist/a.txt/file", "ENOTDIR"),
        ("app/dist/pages/file", "app/dist/a.txt"),
        ("app/dist/pages/up/b.txt", "app/dist/b.txt"),
        ("app/dist/pages/../a.txt", "app/dist/a.txt"),
        ("app/dist/../one.txt", "app/one.txt"),
        ("app/dist/loop", "ELOOP"),
        ("app/dist/dangling", "ENOENT"),
        ("app/dist/host", "outside"),
        ("app/dist/../../host.txt", "outside"),
        ("app", "outside"),
        ("host.txt", "outside"),
    ] {
        assert_eq!(located(base, path, true), expected, "{path}");
    }
    // Only the symlink at the end of the path isn't followed.
    assert_eq!(
        located(base, "app/dist/pages/file", false),
        "app/dist/pages/file"
    );
    assert_eq!(located(base, "app/dist/host", false), "app/dist/host");
    assert_eq!(
        located(base, "app/dist/pages/up/pages/file", false),
        "app/dist/pages/file"
    );

    assert!(contains(&base.join("app/dist/b.txt")));
    assert!(!contains(&base.join("app/dist/late.txt")));
    let content = |path: &str| &locate(&base.join(path), true).unwrap().unwrap().1.content;
    assert!(
        matches!(content("app/dist/b.txt"), Content::File(bytes) if bytes == b"app/dist/b.txt")
    );
    let Content::Directory(names) = content("app/dist") else {
        panic!("a directory");
    };
    assert_eq!(
        names,
        &["a.txt", "b.txt", "dangling", "host", "loop", "pages"]
    );

    // What module resolution looks at in the directories around the embedded ones.
    let beside = |path: &str| beside(&base.join(path));
    assert!(matches!(beside("app"), Some(Beside::Directory)));
    assert!(matches!(beside("app/package.json"), Some(Beside::Missing)));
    assert!(
        matches!(beside("package.json"), Some(Beside::PackageJson(text)) if text == b"package.json")
    );
    assert!(matches!(beside("node_modules"), Some(Beside::Missing)));
    // This directory exists, so what it holds is only known to the host.
    assert!(beside("app/node_modules").is_none());
    assert!(beside("host.txt").is_none());
}
