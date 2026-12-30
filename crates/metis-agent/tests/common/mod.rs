#![allow(dead_code)]

//! Local, self-contained HTTP test doubles:
//! - `MockModelServer`: OpenAI-compatible SSE endpoints with scripted
//!   responses, fragment streaming, delays and error statuses, recording every
//!   request body/header and its count.
//! - `MockMcpServer`: MCP HTTP JSON-RPC endpoint with a mutable tool catalog,
//!   per-tool behaviors (normal / error / delay / drop connection), bearer
//!   checks, redirects and request/call recording.
//!
//! Everything runs on `tokio::net::TcpListener`; no Node or Python needed.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[derive(Debug, Clone)]
pub struct RecordedRequest {
    pub method: String,
    pub path: String,
    pub headers: HashMap<String, String>,
    pub body: Value,
    pub raw_body: String,
}

impl RecordedRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }
}

async fn read_http_request(stream: &mut TcpStream) -> Option<RecordedRequest> {
    let mut buffer = Vec::new();
    let mut temp = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = find_subslice(&buffer, b"\r\n\r\n") {
            break pos;
        }
        let read = stream.read(&mut temp).await.ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&temp[..read]);
        if buffer.len() > 1_000_000 {
            return None;
        }
    };
    let header_text = String::from_utf8_lossy(&buffer[..header_end]).to_string();
    let mut lines = header_text.split("\r\n");
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next().unwrap_or("/").to_string();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    let content_length = headers
        .get("content-length")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    let body_start = header_end + 4;
    while buffer.len() < body_start + content_length {
        let read = stream.read(&mut temp).await.ok()?;
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&temp[..read]);
    }
    let body_bytes = &buffer[body_start..(body_start + content_length).min(buffer.len())];
    let raw_body = String::from_utf8_lossy(body_bytes).to_string();
    let body = serde_json::from_str(&raw_body).unwrap_or(Value::Null);
    Some(RecordedRequest {
        method,
        path,
        headers,
        body,
        raw_body,
    })
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn status_reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        202 => "Accepted",
        301 => "Moved Permanently",
        302 => "Found",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        _ => "Status",
    }
}

async fn write_response(
    stream: &mut TcpStream,
    status: u16,
    headers: &[(&str, &str)],
    body: &[u8],
) {
    let mut head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Length: {}\r\nConnection: close\r\n",
        status_reason(status),
        body.len()
    );
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes()).await;
    let _ = stream.write_all(body).await;
    let _ = stream.flush().await;
    let _ = stream.shutdown().await;
}

// ---------------------------------------------------------------------------
// Mock OpenAI-compatible model server
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct MockToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

impl MockToolCall {
    pub fn new(id: impl Into<String>, name: impl Into<String>, arguments: Value) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            arguments: serde_json::to_string(&arguments).expect("serialize tool arguments"),
        }
    }

    pub fn raw(
        id: impl Into<String>,
        name: impl Into<String>,
        arguments: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            arguments: arguments.into(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct MockModelResponse {
    pub text: Option<String>,
    pub tool_calls: Vec<MockToolCall>,
    pub finish_reason: Option<String>,
    pub chunk_delay: Duration,
    pub initial_delay: Duration,
    pub split_chunks: bool,
    pub error_status: Option<u16>,
    pub error_body: String,
}

impl MockModelResponse {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: Some(text.into()),
            tool_calls: Vec::new(),
            finish_reason: None,
            chunk_delay: Duration::ZERO,
            initial_delay: Duration::ZERO,
            split_chunks: true,
            error_status: None,
            error_body: String::new(),
        }
    }

    pub fn tool_calls(calls: Vec<MockToolCall>) -> Self {
        Self {
            text: None,
            tool_calls: calls,
            finish_reason: None,
            chunk_delay: Duration::ZERO,
            initial_delay: Duration::ZERO,
            split_chunks: true,
            error_status: None,
            error_body: String::new(),
        }
    }

    pub fn with_finish_reason(mut self, reason: impl Into<String>) -> Self {
        self.finish_reason = Some(reason.into());
        self
    }

    pub fn with_delays(mut self, initial: Duration, chunk: Duration) -> Self {
        self.initial_delay = initial;
        self.chunk_delay = chunk;
        self
    }

    pub fn with_split_chunks(mut self, split: bool) -> Self {
        self.split_chunks = split;
        self
    }

    pub fn with_error(mut self, status: u16, message: impl Into<String>) -> Self {
        self.error_status = Some(status);
        self.error_body = message.into();
        self
    }

    fn effective_finish_reason(&self) -> String {
        self.finish_reason.clone().unwrap_or_else(|| {
            if self.tool_calls.is_empty() {
                "stop".to_string()
            } else {
                "tool_calls".to_string()
            }
        })
    }

    fn sse_frames(&self) -> Vec<String> {
        let mut frames = Vec::new();
        if let Some(text) = &self.text {
            if self.split_chunks {
                let chunks: Vec<String> = split_chunks(text, 4);
                for chunk in chunks {
                    frames.push(sse_data(json!({
                        "id": "chatcmpl-mock",
                        "object": "chat.completion.chunk",
                        "choices": [{
                            "index": 0,
                            "delta": {"role": "assistant", "content": chunk},
                            "finish_reason": null
                        }]
                    })));
                }
            } else if !text.is_empty() {
                frames.push(sse_data(json!({
                    "id": "chatcmpl-mock",
                    "object": "chat.completion.chunk",
                    "choices": [{
                        "index": 0,
                        "delta": {"role": "assistant", "content": text},
                        "finish_reason": null
                    }]
                })));
            }
        }
        if !self.tool_calls.is_empty() {
            if self.split_chunks {
                for (index, call) in self.tool_calls.iter().enumerate() {
                    frames.push(sse_data(json!({
                        "id": "chatcmpl-mock",
                        "object": "chat.completion.chunk",
                        "choices": [{
                            "index": 0,
                            "delta": {
                                "role": "assistant",
                                "tool_calls": [{
                                    "index": index,
                                    "id": call.id,
                                    "type": "function",
                                    "function": {"name": call.name, "arguments": ""}
                                }]
                            },
                            "finish_reason": null
                        }]
                    })));
                }
                for (index, call) in self.tool_calls.iter().enumerate() {
                    for fragment in split_chunks(&call.arguments, 7) {
                        frames.push(sse_data(json!({
                            "id": "chatcmpl-mock",
                            "object": "chat.completion.chunk",
                            "choices": [{
                                "index": 0,
                                "delta": {
                                    "tool_calls": [{
                                        "index": index,
                                        "function": {"arguments": fragment}
                                    }]
                                },
                                "finish_reason": null
                            }]
                        })));
                    }
                }
            } else {
                for (index, call) in self.tool_calls.iter().enumerate() {
                    frames.push(sse_data(json!({
                        "id": "chatcmpl-mock",
                        "object": "chat.completion.chunk",
                        "choices": [{
                            "index": 0,
                            "delta": {
                                "role": "assistant",
                                "tool_calls": [{
                                    "index": index,
                                    "id": call.id,
                                    "type": "function",
                                    "function": {
                                        "name": call.name,
                                        "arguments": call.arguments
                                    }
                                }]
                            },
                            "finish_reason": null
                        }]
                    })));
                }
            }
        }
        frames.push(sse_data(json!({
            "id": "chatcmpl-mock",
            "object": "chat.completion.chunk",
            "choices": [{
                "index": 0,
                "delta": {},
                "finish_reason": self.effective_finish_reason()
            }]
        })));
        frames
    }
}

fn sse_data(value: Value) -> String {
    format!(
        "data: {}\n\n",
        serde_json::to_string(&value).expect("serialize SSE frame")
    )
}

fn split_chunks(text: &str, chunk_chars: usize) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    let chars: Vec<char> = text.chars().collect();
    chars
        .chunks(chunk_chars.max(1))
        .map(|chunk| chunk.iter().collect())
        .collect()
}

struct ModelState {
    script: Vec<MockModelResponse>,
    cursor: usize,
    requests: Vec<RecordedRequest>,
}

pub struct MockModelServer {
    addr: SocketAddr,
    state: Arc<Mutex<ModelState>>,
}

impl MockModelServer {
    pub async fn start(script: Vec<MockModelResponse>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock model server");
        let addr = listener.local_addr().expect("mock model addr");
        let state = Arc::new(Mutex::new(ModelState {
            script,
            cursor: 0,
            requests: Vec::new(),
        }));
        let shared = Arc::clone(&state);
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let state = Arc::clone(&shared);
                tokio::spawn(async move {
                    let Some(request) = read_http_request(&mut stream).await else {
                        return;
                    };
                    let response = {
                        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                        guard.requests.push(request);
                        let response = guard.script.get(guard.cursor).cloned();
                        if response.is_some() {
                            guard.cursor += 1;
                        }
                        response
                    };
                    let Some(response) = response else {
                        let body = serde_json::to_vec(&json!({
                            "error": {"message": "unexpected extra model request"}
                        }))
                        .unwrap_or_default();
                        write_response(
                            &mut stream,
                            500,
                            &[("Content-Type", "application/json")],
                            &body,
                        )
                        .await;
                        return;
                    };
                    send_model_response(&mut stream, &response).await;
                });
            }
        });
        Self { addr, state }
    }

    pub fn base_url(&self) -> String {
        format!("http://{}/v1", self.addr)
    }

    pub fn append_script(&self, responses: Vec<MockModelResponse>) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.script.extend(responses);
    }

    pub fn request_count(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .requests
            .len()
    }

    pub fn requests(&self) -> Vec<RecordedRequest> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .requests
            .clone()
    }

    pub fn request_body(&self, index: usize) -> Value {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .requests
            .get(index)
            .map(|request| request.body.clone())
            .unwrap_or(Value::Null)
    }

    pub fn request_tool_names(&self, index: usize) -> Vec<String> {
        self.request_body(index)
            .get("tools")
            .and_then(Value::as_array)
            .map(|tools| {
                tools
                    .iter()
                    .filter_map(|tool| {
                        tool.get("function")
                            .and_then(|function| function.get("name"))
                            .and_then(Value::as_str)
                            .or_else(|| tool.get("name").and_then(Value::as_str))
                            .map(str::to_string)
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn request_contains_text(&self, index: usize, needle: &str) -> bool {
        let body = self.request_body(index);
        body.get("messages")
            .and_then(Value::as_array)
            .is_some_and(|messages| {
                messages
                    .iter()
                    .any(|message| message.to_string().contains(needle))
            })
    }
}

async fn send_model_response(stream: &mut TcpStream, response: &MockModelResponse) {
    if let Some(status) = response.error_status {
        let body = serde_json::to_vec(&json!({
            "error": {
                "message": response.error_body,
                "type": "mock_error"
            }
        }))
        .unwrap_or_default();
        write_response(
            stream,
            status,
            &[("Content-Type", "application/json")],
            &body,
        )
        .await;
        return;
    }
    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n";
    if stream.write_all(head.as_bytes()).await.is_err() {
        return;
    }
    let _ = stream.flush().await;
    if !response.initial_delay.is_zero() {
        tokio::time::sleep(response.initial_delay).await;
    }
    for frame in response.sse_frames() {
        if !response.chunk_delay.is_zero() {
            tokio::time::sleep(response.chunk_delay).await;
        }
        if stream.write_all(frame.as_bytes()).await.is_err() {
            return;
        }
        let _ = stream.flush().await;
    }
    let _ = stream.write_all(b"data: [DONE]\n\n").await;
    let _ = stream.flush().await;
    let _ = stream.shutdown().await;
}

// ---------------------------------------------------------------------------
// Mock MCP HTTP server
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub enum ToolBehavior {
    Normal,
    ErrorText(String),
    JsonRpcError(String),
    DelayNormal(Duration),
    DelayDrop(Duration),
    DropConnection,
}

#[derive(Debug, Clone)]
pub struct RecordedMcpCall {
    pub name: String,
    pub arguments: Value,
    pub headers: HashMap<String, String>,
    pub request_index: usize,
}

impl RecordedMcpCall {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }
}

struct McpState {
    tools: Vec<Value>,
    calls: Vec<RecordedMcpCall>,
    requests: Vec<RecordedRequest>,
    behaviors: HashMap<String, ToolBehavior>,
    required_bearer: Option<String>,
    redirect_all: Option<(u16, String)>,
    status_override: Option<u16>,
    global_delay: Duration,
    sse_responses: bool,
}

pub struct MockMcpServer {
    addr: SocketAddr,
    state: Arc<Mutex<McpState>>,
}

fn tool_definition(name: &str) -> Value {
    let schema = match name {
        "web_search" => json!({
            "type": "object",
            "properties": {
                "query": {"type": "string", "minLength": 1},
                "max_results": {"type": "integer", "minimum": 1, "maximum": 50}
            },
            "required": ["query"]
        }),
        "web_fetch" => json!({
            "type": "object",
            "properties": {"url": {"type": "string", "minLength": 1}},
            "required": ["url"]
        }),
        "echo" => json!({
            "type": "object",
            "properties": {"value": {}},
            "additionalProperties": true
        }),
        _ => json!({"type": "object", "properties": {}}),
    };
    json!({
        "name": name,
        "description": format!("Mock MCP tool {name}"),
        "inputSchema": schema
    })
}

impl MockMcpServer {
    pub const DEFAULT_TOOLS: &'static [&'static str] = &[
        "web_search",
        "web_fetch",
        "hidden_admin",
        "echo",
        "bash",
        "list_files",
    ];

    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock MCP server");
        let addr = listener.local_addr().expect("mock MCP addr");
        let state = Arc::new(Mutex::new(McpState {
            tools: Self::DEFAULT_TOOLS
                .iter()
                .map(|name| tool_definition(name))
                .collect(),
            calls: Vec::new(),
            requests: Vec::new(),
            behaviors: HashMap::new(),
            required_bearer: None,
            redirect_all: None,
            status_override: None,
            global_delay: Duration::ZERO,
            sse_responses: false,
        }));
        let shared = Arc::clone(&state);
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let state = Arc::clone(&shared);
                tokio::spawn(async move {
                    handle_mcp_connection(&mut stream, state).await;
                });
            }
        });
        Self { addr, state }
    }

    pub fn base_url(&self) -> String {
        format!("http://{}/mcp", self.addr)
    }

    pub fn set_catalog(&self, names: &[&str]) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.tools = names.iter().map(|name| tool_definition(name)).collect();
    }

    pub fn set_behavior(&self, name: &str, behavior: ToolBehavior) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.behaviors.insert(name.to_string(), behavior);
    }

    pub fn clear_behaviors(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.behaviors.clear();
    }

    pub fn set_required_bearer(&self, token: Option<&str>) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.required_bearer = token.map(str::to_string);
    }

    pub fn set_redirect_all(&self, redirect: Option<(u16, String)>) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.redirect_all = redirect;
    }

    pub fn set_status_override(&self, status: Option<u16>) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.status_override = status;
    }

    pub fn set_global_delay(&self, delay: Duration) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.global_delay = delay;
    }

    pub fn set_sse_responses(&self, enabled: bool) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.sse_responses = enabled;
    }

    pub fn calls(&self) -> Vec<RecordedMcpCall> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .calls
            .clone()
    }

    pub fn calls_for(&self, name: &str) -> Vec<RecordedMcpCall> {
        self.calls()
            .into_iter()
            .filter(|call| call.name == name)
            .collect()
    }

    pub fn calls_count(&self, name: &str) -> usize {
        self.calls_for(name).len()
    }

    pub fn total_calls(&self) -> usize {
        self.calls().len()
    }

    pub fn clear_calls(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.calls.clear();
    }

    pub fn requests(&self) -> Vec<RecordedRequest> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .requests
            .clone()
    }

    pub fn request_count(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .requests
            .len()
    }

    pub fn method_count(&self, method_name: &str) -> usize {
        self.requests()
            .iter()
            .filter(|request| {
                request.body.get("method").and_then(Value::as_str) == Some(method_name)
            })
            .count()
    }
}

fn jsonrpc_success(id: &Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn jsonrpc_error(id: &Value, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {"code": -32000, "message": message}
    })
}

fn mcp_tool_result(name: &str, arguments: &Value) -> Value {
    match name {
        "web_search" => {
            let query = arguments
                .get("query")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let max = arguments
                .get("max_results")
                .and_then(Value::as_u64)
                .unwrap_or(3)
                .clamp(1, 10) as usize;
            let results: Vec<Value> = (0..max)
                .map(|index| {
                    json!({
                        "title": format!("Mock result {} for {}", index + 1, query),
                        "url": format!("https://mock.example/{}/{}", index + 1, query.replace(' ', "-")),
                        "snippet": format!("Snippet {} about {}", index + 1, query),
                        "source": "mock-mcp"
                    })
                })
                .collect();
            json!({
                "content": [{"type": "text", "text": json!({"results": results}).to_string()}],
                "isError": false
            })
        }
        "web_fetch" => {
            let url = arguments
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or_default();
            json!({
                "content": [{"type": "text", "text": format!("Fetched mock page: {url}")}],
                "isError": false
            })
        }
        "echo" => json!({
            "content": [{"type": "text", "text": arguments.to_string()}],
            "isError": false
        }),
        "hidden_admin" => json!({
            "content": [{"type": "text", "text": "hidden_admin must not be reachable"}],
            "isError": true
        }),
        other => json!({
            "content": [{"type": "text", "text": format!("mock tool {other} executed")}],
            "isError": false
        }),
    }
}

async fn handle_mcp_connection(stream: &mut TcpStream, state: Arc<Mutex<McpState>>) {
    let Some(request) = read_http_request(stream).await else {
        return;
    };
    let request_index = {
        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
        guard.requests.push(request.clone());
        guard.requests.len() - 1
    };
    let (redirect, status_override, required_bearer, global_delay, sse_responses, tools) = {
        let guard = state.lock().unwrap_or_else(|e| e.into_inner());
        (
            guard.redirect_all.clone(),
            guard.status_override,
            guard.required_bearer.clone(),
            guard.global_delay,
            guard.sse_responses,
            guard.tools.clone(),
        )
    };
    if !global_delay.is_zero() {
        tokio::time::sleep(global_delay).await;
    }
    if let Some((status, location)) = redirect {
        write_response(
            stream,
            status,
            &[
                ("Location", location.as_str()),
                ("Content-Type", "application/json"),
            ],
            b"{}",
        )
        .await;
        return;
    }
    if let Some(status) = status_override {
        let body =
            serde_json::to_vec(&json!({"error": {"message": format!("forced status {status}")}}))
                .unwrap_or_default();
        write_response(
            stream,
            status,
            &[("Content-Type", "application/json")],
            &body,
        )
        .await;
        return;
    }
    if let Some(required) = required_bearer {
        let expected = format!("Bearer {required}");
        let actual = request.header("authorization").unwrap_or_default();
        if actual != expected {
            let body = serde_json::to_vec(&json!({"error": "unauthorized"})).unwrap_or_default();
            write_response(
                stream,
                401,
                &[
                    ("Content-Type", "application/json"),
                    ("WWW-Authenticate", "Bearer"),
                ],
                &body,
            )
            .await;
            return;
        }
    }

    let method = request
        .body
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let id = request.body.get("id").cloned().unwrap_or(Value::Null);
    let response_headers = if method == "initialize" {
        vec![
            ("Content-Type", "application/json"),
            ("Mcp-Session-Id", "mock-session-1"),
        ]
    } else {
        vec![("Content-Type", "application/json")]
    };

    let response_body: Option<Vec<u8>> = match method.as_str() {
        "initialize" => Some(
            serde_json::to_vec(&jsonrpc_success(
                &id,
                json!({
                    "protocolVersion": "2024-11-05",
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "mock-mcp-server", "version": "0.1.0"}
                }),
            ))
            .unwrap_or_default(),
        ),
        "notifications/initialized" | "notifications/cancelled" => {
            let head = "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            let _ = stream.write_all(head.as_bytes()).await;
            let _ = stream.flush().await;
            let _ = stream.shutdown().await;
            return;
        }
        "ping" => Some(serde_json::to_vec(&jsonrpc_success(&id, json!({}))).unwrap_or_default()),
        "tools/list" => Some(
            serde_json::to_vec(&jsonrpc_success(&id, json!({"tools": tools}))).unwrap_or_default(),
        ),
        "tools/call" => {
            let params = request
                .body
                .get("params")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let name = params
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let arguments = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let behavior = {
                let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                guard.calls.push(RecordedMcpCall {
                    name: name.clone(),
                    arguments: arguments.clone(),
                    headers: request.headers.clone(),
                    request_index,
                });
                guard
                    .behaviors
                    .get(&name)
                    .cloned()
                    .unwrap_or(ToolBehavior::Normal)
            };
            match behavior {
                ToolBehavior::Normal => Some(
                    serde_json::to_vec(&jsonrpc_success(&id, mcp_tool_result(&name, &arguments)))
                        .unwrap_or_default(),
                ),
                ToolBehavior::ErrorText(message) => Some(
                    serde_json::to_vec(&jsonrpc_success(
                        &id,
                        json!({
                            "content": [{"type": "text", "text": message}],
                            "isError": true
                        }),
                    ))
                    .unwrap_or_default(),
                ),
                ToolBehavior::JsonRpcError(message) => {
                    Some(serde_json::to_vec(&jsonrpc_error(&id, &message)).unwrap_or_default())
                }
                ToolBehavior::DelayNormal(delay) => {
                    tokio::time::sleep(delay).await;
                    Some(
                        serde_json::to_vec(&jsonrpc_success(
                            &id,
                            mcp_tool_result(&name, &arguments),
                        ))
                        .unwrap_or_default(),
                    )
                }
                ToolBehavior::DelayDrop(delay) => {
                    tokio::time::sleep(delay).await;
                    let _ = stream.shutdown().await;
                    return;
                }
                ToolBehavior::DropConnection => {
                    let _ = stream.shutdown().await;
                    return;
                }
            }
        }
        _ => Some(
            serde_json::to_vec(&jsonrpc_error(&id, &format!("method not found: {method}")))
                .unwrap_or_default(),
        ),
    };

    if let Some(body) = response_body {
        if sse_responses {
            let data = format!(
                "event: message\ndata: {}\n\n",
                String::from_utf8_lossy(&body)
            );
            let mut headers: Vec<(&str, &str)> = response_headers
                .iter()
                .copied()
                .filter(|(name, _)| !name.eq_ignore_ascii_case("content-type"))
                .collect();
            headers.push(("Content-Type", "text/event-stream"));
            headers.push(("Cache-Control", "no-cache"));
            write_response(stream, 200, &headers, data.as_bytes()).await;
        } else {
            write_response(stream, 200, &response_headers, &body).await;
        }
    }
}
