//! Redaction helpers for events, receipts and logs.
//!
//! `tracing` and UI events must never contain credentials, full search
//! queries or raw tool arguments. Only shape/length metadata survives.

use serde_json::{Map, Value, json};

const SENSITIVE_KEY_PARTS: &[&str] = &[
    "api_key",
    "apikey",
    "token",
    "secret",
    "password",
    "passwd",
    "authorization",
    "cookie",
    "credential",
    "private_key",
    "bearer",
];

const CONTENT_KEYS: &[&str] = &[
    "query", "q", "prompt", "content", "text", "body", "message", "input", "question", "message",
];

const MAX_STRING_PREVIEW: usize = 24;
const MAX_ARRAY_ITEMS: usize = 3;
const MAX_DEPTH: usize = 4;

/// Produce a redacted, bounded JSON string suitable for `ToolRequested`.
///
/// - Credential-like keys become `"[redacted]"`.
/// - Free-text/query keys become `"<redacted: N chars>"`.
/// - Other long strings are truncated with a length marker.
/// - Arrays are shortened and nesting depth is capped.
pub fn redact_args(args: &Value) -> String {
    let redacted = redact_value(args, 0);
    let text = serde_json::to_string(&redacted).unwrap_or_else(|_| "{}".to_string());
    truncate_chars(&text, 320)
}

fn redact_value(value: &Value, depth: usize) -> Value {
    if depth >= MAX_DEPTH {
        return Value::String("<max-depth>".to_string());
    }
    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) => value.clone(),
        Value::String(s) => Value::String(format!("<string: {} chars>", s.chars().count())),
        Value::Array(items) => {
            let mut out: Vec<Value> = items
                .iter()
                .take(MAX_ARRAY_ITEMS)
                .map(|v| redact_value(v, depth + 1))
                .collect();
            if items.len() > MAX_ARRAY_ITEMS {
                out.push(json!(format!(
                    "<{} more items>",
                    items.len() - MAX_ARRAY_ITEMS
                )));
            }
            Value::Array(out)
        }
        Value::Object(map) => redact_object(map, depth),
    }
}

fn redact_object(map: &Map<String, Value>, depth: usize) -> Value {
    let mut out = Map::new();
    for (key, value) in map {
        let lower = key.to_ascii_lowercase();
        if SENSITIVE_KEY_PARTS.iter().any(|part| lower.contains(part)) {
            out.insert(key.clone(), Value::String("[redacted]".to_string()));
            continue;
        }
        if CONTENT_KEYS.iter().any(|part| lower == *part) {
            let len = match value {
                Value::String(s) => s.chars().count(),
                other => other.to_string().chars().count(),
            };
            out.insert(
                key.clone(),
                Value::String(format!("<redacted: {len} chars>")),
            );
            continue;
        }
        match value {
            Value::String(s) if s.chars().count() > MAX_STRING_PREVIEW => {
                let preview: String = s.chars().take(MAX_STRING_PREVIEW).collect();
                out.insert(
                    key.clone(),
                    Value::String(format!("{preview}...<{} chars>", s.chars().count())),
                );
            }
            Value::String(s) => {
                out.insert(key.clone(), Value::String(s.clone()));
            }
            other => {
                out.insert(key.clone(), redact_value(other, depth + 1));
            }
        }
    }
    Value::Object(out)
}

/// Make arbitrary error/result text safe for receipts, events and logs.
///
/// Collapses whitespace, removes control characters and bounds the length.
/// Credential-looking substrings are replaced with `[redacted]`.
pub fn summarize_text(text: &str, max_chars: usize) -> String {
    let collapsed: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let redacted = redact_inline_secrets(&collapsed);
    truncate_chars(&redacted, max_chars)
}

fn redact_inline_secrets(text: &str) -> String {
    let mut out = Vec::new();
    let mut redact_next = false;
    for token in text.split_whitespace() {
        let lower = token.to_ascii_lowercase();
        if redact_next {
            out.push("[redacted]".to_string());
            redact_next = lower == "bearer" || lower == "bearer:" || lower == "authorization:";
            continue;
        }
        if lower == "authorization"
            || lower == "authorization:"
            || lower == "bearer"
            || lower == "bearer:"
        {
            out.push("[redacted]".to_string());
            redact_next = true;
            continue;
        }
        if (lower.starts_with("bearer") && token.len() > 7)
            || lower.starts_with("authorization:")
            || (lower.starts_with("sk-") && token.len() > 3)
        {
            out.push("[redacted]".to_string());
            if lower.starts_with("authorization:") {
                redact_next = true;
            }
            continue;
        }
        out.push(token.to_string());
    }
    out.join(" ")
}

pub fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_string()
    } else {
        let mut out: String = text.chars().take(max_chars).collect();
        out.push_str("...<truncated>");
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_queries_and_credentials() {
        let value = json!({
            "query": "这是一个很长的完整查询正文",
            "api_key": "sk-secret-sentinel",
            "max_results": 5,
            "url": "https://example.com/a/very/long/path/that/keeps/going/and/going"
        });
        let out = redact_args(&value);
        assert!(!out.contains("完整查询正文"));
        assert!(!out.contains("sk-secret-sentinel"));
        assert!(out.contains("<redacted: 13 chars>"));
        assert!(out.contains("[redacted]"));
        assert!(out.contains("max_results"));
    }

    #[test]
    fn summarize_strips_bearer_tokens_and_controls() {
        let out = summarize_text("Authorization: Bearer abc.def.ghi\nnext line", 200);
        assert!(!out.contains("abc.def.ghi"));
        assert!(!out.contains('\n'));
    }
}
