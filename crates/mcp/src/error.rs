// SPDX-License-Identifier: Apache-2.0
//! The server's own error documents, in the shape of lunar's
//! (`docs/en/spec/errors.md`), so that a model reads every error the same way.

use serde_json::{Map, Value, json};

use crate::args::ArgError;

/// The most bytes of the message and `why` of an error document, lunar's
/// or the server's; of `hint` and each other string; and of each command
/// of `next`, which keeps at most [`NEXT_LIMIT`] of them.
const TEXT_LIMIT: usize = 2000;
const SHORT_LIMIT: usize = 500;
const COMMAND_LIMIT: usize = 300;
const NEXT_LIMIT: usize = 10;
/// The most bytes of an error document as a result, `mcp` included.
const DOC_LIMIT: usize = 16 * 1024;

/// `text` cut to at most `limit` bytes at a character boundary, with `…`
/// when it was cut.
pub(crate) fn cut(text: &str, limit: usize) -> String {
    const MORE: &str = "…";
    if text.len() <= limit {
        return text.to_string();
    }
    let mut end = limit.saturating_sub(MORE.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{MORE}", &text[..end])
}

/// Cuts the strings of the error document `doc` (message and `why` to
/// [`TEXT_LIMIT`] bytes, the others to [`SHORT_LIMIT`], `next` to
/// [`NEXT_LIMIT`] commands of [`COMMAND_LIMIT`] bytes), so that any error
/// fits a result.
pub(crate) fn fit(doc: &mut Map<String, Value>) {
    let Some(Value::Object(error)) = doc.get_mut("error") else {
        return;
    };
    for (key, value) in error.iter_mut() {
        let limit = match key.as_str() {
            "message" | "why" => TEXT_LIMIT,
            _ => SHORT_LIMIT,
        };
        match value {
            Value::String(text) => *text = cut(text, limit),
            Value::Array(items) => {
                items.truncate(NEXT_LIMIT);
                for item in items {
                    match item {
                        Value::String(text) => *text = cut(text, COMMAND_LIMIT),
                        _ => *item = Value::Null,
                    }
                }
            }
            Value::Object(_) => *value = Value::Null,
            _ => {}
        }
    }
}

/// The error document `doc` with `mcp` added, within [`DOC_LIMIT`] bytes:
/// when the cut strings are still too many (JSON escapes grow them), keys
/// other than `schema_version` and `error` go, then `why` and `next`, and
/// the message and hint are cut further.
pub(crate) fn with_mcp(mut doc: Map<String, Value>, mcp: Value) -> Value {
    fit(&mut doc);
    doc.insert("mcp".into(), mcp);
    let size = |doc: &Map<String, Value>| serde_json::to_vec(doc).map_or(usize::MAX, |v| v.len());
    if size(&doc) > DOC_LIMIT {
        // An error document is `schema_version` and `error`; whatever else
        // a lunar put there goes first.
        doc.retain(|key, _| matches!(key.as_str(), "schema_version" | "error" | "mcp"));
    }
    if size(&doc) > DOC_LIMIT
        && let Some(Value::Object(error)) = doc.get_mut("error")
    {
        error.insert("why".into(), Value::Null);
        error.insert("next".into(), Value::Array(Vec::new()));
        if let Some(Value::String(message)) = error.get_mut("message") {
            *message = cut(message, SHORT_LIMIT);
        }
        if let Some(Value::String(hint)) = error.get_mut("hint") {
            *hint = cut(hint, COMMAND_LIMIT);
        }
    }
    Value::Object(doc)
}

/// `{"schema_version": 1, "error": {...}}`.
pub(crate) fn error_doc(
    code: &str,
    message: &str,
    why: Option<&str>,
    hint: &str,
    next: &[&str],
    exit_code: u8,
) -> Map<String, Value> {
    let doc = json!({
        "schema_version": 1,
        "error": {
            "code": code,
            "message": message,
            "at": null,
            "why": why,
            "hint": hint,
            "next": next,
            "exit_code": exit_code,
        }
    });
    match doc {
        Value::Object(mut map) => {
            fit(&mut map);
            map
        }
        _ => Map::new(),
    }
}

/// A refused argument (`cli.argument_invalid`, exit code 4 like lunar's).
pub(crate) fn argument_doc(err: &ArgError) -> Map<String, Value> {
    error_doc(
        "cli.argument_invalid",
        &err.0,
        None,
        "fix the argument (see the tool's input schema) and call the tool again",
        &[],
        4,
    )
}
