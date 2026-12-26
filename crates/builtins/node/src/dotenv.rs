// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The `.env` file format of `util.parseEnv` and `process.loadEnvFile`, as Node.js's
//! `src/node_dotenv.cc` parses it.

use std::collections::BTreeMap;

/// Whether `c` is one of the characters the parser trims, which don't include `\r`.
fn is_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n')
}

/// `text` after its first newline, or the empty string if it has none.
fn after_newline(text: &str) -> &str {
    text.split_once('\n').map_or("", |(_, rest)| rest)
}

/// Node.js's `Dotenv::ParseContent`: the variables that `source` sets, by name. The last value of
/// a variable counts.
pub(crate) fn parse(source: &str) -> BTreeMap<String, String> {
    let mut variables = BTreeMap::new();
    let source = source.replace('\r', "");
    let mut content = source.trim_matches(is_space);
    while !content.is_empty() {
        if content.starts_with(['\n', '#']) {
            content = after_newline(content);
            continue;
        }
        let Some(end) = content.find(['=', '\n']) else {
            break;
        };
        let rest = &content[end + 1..];
        if content[end..].starts_with('\n') {
            content = rest.trim_matches(is_space);
            continue;
        }
        let mut key = content[..end].trim_matches(is_space);
        content = rest;
        if content.is_empty() || content.starts_with('\n') {
            variables.insert(key.to_string(), String::new());
            continue;
        }
        content = content.trim_matches(is_space);
        if key.is_empty() {
            continue;
        }
        if let Some(name) = key.strip_prefix("export ") {
            key = name.trim_matches(is_space);
        }
        let Some(first) = content.chars().next() else {
            variables.insert(key.to_string(), String::new());
            break;
        };
        let line = content.split_once('\n').map_or(content, |(line, _)| line);
        let quote = Some(first).filter(|first| matches!(first, '"' | '\'' | '`'));
        let value = match quote.map(|quote| content[1..].split_once(quote)) {
            // The rest of the line after the closing quote is skipped.
            Some(Some((value, rest))) => {
                content = after_newline(rest);
                let value = if first == '"' {
                    value.replace("\\n", "\n")
                } else {
                    value.to_string()
                };
                variables.insert(key.to_string(), value);
                continue;
            }
            Some(None) => line,
            None => line
                .split_once('#')
                .map_or(line, |(value, _)| value)
                .trim_matches(is_space),
        };
        variables.insert(key.to_string(), value.to_string());
        content = after_newline(content).trim_matches(is_space);
    }
    variables
}
