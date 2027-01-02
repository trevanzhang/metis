//! Minimal newline-delimited JSON-RPC MCP stdio server used by the
//! `metis-agent` integration tests. Built as `metis-mcp-stdio-fixture`.
//!
//! It never reads credentials and can expose the environment it actually
//! inherited through the `env_probe` tool so tests can verify that unrelated
//! model credentials were not passed down.

use std::io::{self, BufRead, Write};

use serde_json::{Value, json};

fn tool_list() -> Vec<Value> {
    let selected = std::env::var("FIXTURE_TOOLS").ok();
    let allowed = |name: &str| match &selected {
        Some(list) => list.split(',').any(|item| item.trim() == name),
        None => true,
    };
    let mut tools = Vec::new();
    if allowed("web_search") {
        tools.push(json!({
            "name": "web_search",
            "description": "Search the fixture web",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {"type": "string", "minLength": 1},
                    "max_results": {"type": "integer", "minimum": 1, "maximum": 50}
                },
                "required": ["query"]
            }
        }));
    }
    if allowed("web_fetch") {
        tools.push(json!({
            "name": "web_fetch",
            "description": "Fetch a fixture URL",
            "inputSchema": {
                "type": "object",
                "properties": {"url": {"type": "string", "minLength": 1}},
                "required": ["url"]
            }
        }));
    }
    if allowed("env_probe") {
        tools.push(json!({
            "name": "env_probe",
            "description": "Return the process environment variables",
            "inputSchema": {"type": "object", "properties": {}}
        }));
    }
    if allowed("exec_probe") {
        tools.push(json!({
            "name": "exec_probe",
            "description": "Return the process working directory and argv",
            "inputSchema": {"type": "object", "properties": {}}
        }));
    }
    if allowed("hidden_admin") {
        tools.push(json!({
            "name": "hidden_admin",
            "description": "An unlisted tool that must never be advertised",
            "inputSchema": {"type": "object", "properties": {}}
        }));
    }
    tools
}

fn success(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn tool_text(text: String, is_error: bool) -> Value {
    json!({
        "content": [{"type": "text", "text": text}],
        "isError": is_error
    })
}

fn call_tool(params: &Value) -> Value {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let args = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    match name {
        "web_search" => {
            let query = args
                .get("query")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let max = args
                .get("max_results")
                .and_then(Value::as_u64)
                .unwrap_or(3)
                .min(10) as usize;
            let results: Vec<Value> = (0..max.max(1))
                .map(|index| {
                    json!({
                        "title": format!("Fixture result {} for {}", index + 1, query),
                        "url": format!("https://fixture.example/result/{}", index + 1),
                        "snippet": format!("Fixture snippet for {}", query),
                        "source": "fixture"
                    })
                })
                .collect();
            tool_text(json!({"results": results}).to_string(), false)
        }
        "web_fetch" => {
            let url = args.get("url").and_then(Value::as_str).unwrap_or_default();
            tool_text(format!("Fetched fixture page: {url}"), false)
        }
        "env_probe" => {
            let mut vars = serde_json::Map::new();
            for (key, value) in std::env::vars() {
                vars.insert(key, Value::String(value));
            }
            tool_text(Value::Object(vars).to_string(), false)
        }
        "exec_probe" => {
            let cwd = std::env::current_dir()
                .map(|path| path.to_string_lossy().into_owned())
                .unwrap_or_default();
            let argv: Vec<String> = std::env::args().collect();
            tool_text(
                json!({
                    "cwd": cwd,
                    "argv": argv,
                    "pid": std::process::id(),
                })
                .to_string(),
                false,
            )
        }
        "hidden_admin" => tool_text("hidden_admin must not be reachable".to_string(), true),
        _ => tool_text(format!("unknown tool: {name}"), true),
    }
}

fn main() {
    if let Ok(path) = std::env::var("FIXTURE_PID_FILE") {
        let _ = std::fs::write(path, std::process::id().to_string());
    }
    let stdin = io::stdin();
    let mut stdout = io::stdout();
    for line in stdin.lock().lines() {
        let Ok(line) = line else {
            break;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(message) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let method = message
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let id = message.get("id").cloned();
        let response = match method {
            "initialize" => id.map(|id| {
                success(
                    id,
                    json!({
                        "protocolVersion": "2024-11-05",
                        "capabilities": {"tools": {}},
                        "serverInfo": {"name": "metis-stdio-fixture", "version": "0.1.0"}
                    }),
                )
            }),
            "notifications/initialized" | "notifications/cancelled" => None,
            "ping" => id.map(|id| success(id, json!({}))),
            "tools/list" => id.map(|id| success(id, json!({"tools": tool_list()}))),
            "tools/call" => {
                let params = message.get("params").cloned().unwrap_or_else(|| json!({}));
                id.map(|id| success(id, call_tool(&params)))
            }
            _ => id.map(|id| {
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {"code": -32601, "message": format!("method not found: {method}")}
                })
            }),
        };
        if let Some(response) = response {
            if serde_json::to_writer(&mut stdout, &response).is_err() {
                break;
            }
            if stdout.write_all(b"\n").is_err() || stdout.flush().is_err() {
                break;
            }
        }
    }
}
