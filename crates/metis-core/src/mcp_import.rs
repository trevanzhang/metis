//! Pure parser for pasted MCP JSON configurations (`mcpServers` objects or a
//! bare server map). Parsing never touches the network, never spawns processes,
//! and never writes config or credentials. Error messages never echo secret
//! values (tokens, passwords or environment values).

use std::collections::HashSet;
use std::fmt;
use std::path::Path;

use serde::Deserialize;
use serde_json::Value;

use crate::config::{McpTransportKind, validate_env_var_name, validate_mcp_server_name};

pub const MAX_IMPORT_JSON_BYTES: usize = 512 * 1024;
/// Matches the Windows generic credential blob limit enforced by the desktop
/// credential store so imported env secrets never fail later at save time.
pub const MAX_IMPORT_SECRET_BYTES: usize = 2560;

/// One validated candidate server filled into an editable draft by the UI.
/// `env` and `bearer_token` hold transient plaintext from the pasted JSON and
/// are never written to `config.toml` or included in `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub struct ImportedMcpServer {
    pub name: String,
    pub kind: McpTransportKind,
    pub enabled: bool,
    pub command: String,
    pub args: Vec<String>,
    pub cwd: Option<String>,
    pub env: Vec<(String, String)>,
    pub endpoint: String,
    pub bearer_token: String,
}

impl fmt::Debug for ImportedMcpServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ImportedMcpServer")
            .field("name", &self.name)
            .field("kind", &self.kind)
            .field("enabled", &self.enabled)
            .field("command", &self.command)
            .field("arg_count", &self.args.len())
            .field("cwd", &self.cwd)
            .field(
                "env_keys",
                &self
                    .env
                    .iter()
                    .map(|(key, _)| key.as_str())
                    .collect::<Vec<_>>(),
            )
            .field("has_bearer_token", &!self.bearer_token.is_empty())
            .field("endpoint", &self.endpoint)
            .finish()
    }
}

/// Non-secret validation problem for one entry that could not become a draft.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpImportIssue {
    pub server_name: String,
    pub message: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct McpImportOutcome {
    pub servers: Vec<ImportedMcpServer>,
    pub issues: Vec<McpImportIssue>,
}

/// Ordered map entries preserving duplicate JSON object keys so repeated
/// server names are rejected instead of silently overwritten by `Value`.
struct JsonPairs(Vec<(String, Value)>);

impl<'de> Deserialize<'de> for JsonPairs {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct PairsVisitor;
        impl<'de> serde::de::Visitor<'de> for PairsVisitor {
            type Value = JsonPairs;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON object")
            }

            fn visit_map<M: serde::de::MapAccess<'de>>(
                self,
                mut map: M,
            ) -> Result<Self::Value, M::Error> {
                let mut pairs = Vec::new();
                while let Some((key, value)) = map.next_entry::<String, Value>()? {
                    pairs.push((key, value));
                }
                Ok(JsonPairs(pairs))
            }
        }
        deserializer.deserialize_map(PairsVisitor)
    }
}

struct RootServers {
    wrapped: Option<JsonPairs>,
    top: Vec<(String, Value)>,
}

impl<'de> Deserialize<'de> for RootServers {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct RootVisitor;
        impl<'de> serde::de::Visitor<'de> for RootVisitor {
            type Value = RootServers;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON object with mcpServers or a server map")
            }

            fn visit_map<M: serde::de::MapAccess<'de>>(
                self,
                mut map: M,
            ) -> Result<Self::Value, M::Error> {
                let mut wrapped = None;
                let mut top = Vec::new();
                while let Some(key) = map.next_key::<String>()? {
                    if key == "mcpServers" {
                        if wrapped.is_some() {
                            return Err(serde::de::Error::custom(
                                "duplicate top-level mcpServers key",
                            ));
                        }
                        wrapped = Some(
                            map.next_value::<JsonPairs>()
                                .map_err(|_| serde::de::Error::custom("mcpServers object"))?,
                        );
                    } else {
                        top.push((key, map.next_value::<Value>()?));
                    }
                }
                Ok(RootServers { wrapped, top })
            }
        }
        deserializer.deserialize_map(RootVisitor)
    }
}

fn json_error_message(error: &serde_json::Error) -> String {
    let kind = match error.classify() {
        serde_json::error::Category::Io => "读取错误",
        serde_json::error::Category::Syntax => "语法错误",
        serde_json::error::Category::Data => "结构不符合预期（顶层需为 JSON 对象）",
        serde_json::error::Category::Eof => "内容不完整（意外结束）",
    };
    // Never interpolate the serde message body: Data errors can quote the
    // offending scalar value (which might be a pasted secret).
    format!(
        "JSON 解析失败：{kind}（第 {} 行第 {} 列）",
        error.line(),
        error.column()
    )
}

fn clean_label(raw: &str, max_chars: usize) -> String {
    let filtered: String = raw
        .chars()
        .filter(|ch| !ch.is_control())
        .take(max_chars)
        .collect();
    filtered
}

fn validate_http_url(url: &str) -> Result<String, String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err("请填写 MCP Streamable HTTP URL".to_string());
    }
    if trimmed.chars().any(char::is_whitespace) || trimmed.chars().any(char::is_control) {
        return Err("HTTP URL 不能包含空白或控制字符".to_string());
    }
    if !trimmed.starts_with("http://") && !trimmed.starts_with("https://") {
        return Err("仅支持 Streamable HTTP：url 需以 http:// 或 https:// 开头".to_string());
    }
    Ok(trimmed.to_string())
}

fn extract_bearer(headers: &serde_json::Map<String, Value>) -> Result<String, String> {
    let mut token = String::new();
    for (name, value) in headers {
        if !name.eq_ignore_ascii_case("authorization") {
            return Err(format!(
                "不支持自定义请求头 '{}'（HTTP 导入仅支持 Authorization: Bearer <token>）",
                clean_label(name, 40)
            ));
        }
        let raw = value
            .as_str()
            .ok_or_else(|| "Authorization 请求头必须是字符串".to_string())?
            .trim();
        let token_part = raw
            .get(..7)
            .filter(|prefix| prefix.eq_ignore_ascii_case("bearer "))
            .map(|_| raw[7..].trim())
            .ok_or_else(|| {
                "仅支持 Bearer 鉴权（Authorization: Bearer <token>），不支持 Basic 或其他鉴权方式"
                    .to_string()
            })?;
        if token_part.is_empty() {
            return Err("Bearer Token 不能为空".to_string());
        }
        token = token_part.to_string();
    }
    Ok(token)
}

fn parse_entry(name_raw: &str, entry: &Value) -> Result<ImportedMcpServer, String> {
    let name = name_raw.trim().to_string();
    validate_mcp_server_name(&name)?;
    let object = entry
        .as_object()
        .ok_or_else(|| "服务配置必须是 JSON 对象".to_string())?;

    let mut type_hint: Option<String> = None;
    for key in ["type", "transport"] {
        if let Some(value) = object.get(key)
            && !value.is_null()
        {
            let raw = value
                .as_str()
                .ok_or_else(|| format!("{key} 字段必须是字符串"))?;
            let normalized = raw.trim().to_ascii_lowercase();
            let mapped = match normalized.as_str() {
                "stdio" => "stdio",
                "http" | "streamable-http" | "streamable_http" | "streamablehttp" => "http",
                "sse" => {
                    return Err(
                        "不支持旧版 SSE 传输（仅支持本地 stdio 与 Streamable HTTP）".to_string()
                    );
                }
                _ => {
                    return Err(format!(
                        "未知传输类型 '{}'（仅支持 stdio 与 Streamable HTTP）",
                        clean_label(&normalized, 32)
                    ));
                }
            };
            if let Some(existing) = &type_hint
                && existing != mapped
            {
                return Err("type 与 transport 字段指定的传输方式冲突".to_string());
            }
            type_hint = Some(mapped.to_string());
        }
    }

    let command_str = match object.get("command") {
        Some(value) if !value.is_null() => Some(
            value
                .as_str()
                .ok_or_else(|| "command 字段必须是字符串".to_string())?
                .trim(),
        ),
        _ => None,
    };
    let url_str = match object.get("url") {
        Some(value) if !value.is_null() => Some(
            value
                .as_str()
                .ok_or_else(|| "url 字段必须是字符串".to_string())?
                .trim(),
        ),
        _ => None,
    };
    if command_str.is_some_and(|c| !c.is_empty()) && url_str.is_some_and(|u| !u.is_empty()) {
        return Err("不能同时指定 command 和 url，请明确二选一".to_string());
    }

    let resolved_kind = match type_hint.as_deref() {
        Some("stdio") => {
            if url_str.is_some_and(|u| !u.is_empty()) {
                return Err("type=stdio 的服务不应同时设置 url".to_string());
            }
            McpTransportKind::Stdio
        }
        Some("http") => {
            if command_str.is_some_and(|c| !c.is_empty()) {
                return Err("type=http 的服务不应同时设置 command".to_string());
            }
            McpTransportKind::Http
        }
        _ => {
            if command_str.is_some_and(|c| !c.is_empty()) {
                McpTransportKind::Stdio
            } else if url_str.is_some_and(|u| !u.is_empty()) {
                McpTransportKind::Http
            } else {
                return Err("缺少 command（本地命令）或 url（Streamable HTTP）字段".to_string());
            }
        }
    };

    let enabled = match object.get("disabled").and_then(Value::as_bool) {
        Some(true) => false,
        _ => object
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(true),
    };

    match resolved_kind {
        McpTransportKind::Stdio => {
            let command = command_str
                .filter(|c| !c.is_empty())
                .ok_or_else(|| "本地命令（stdio）服务缺少非空 command".to_string())?;
            if command
                .chars()
                .any(|ch| ch == '\0' || ch == '\n' || ch == '\r')
            {
                return Err("command 不能包含换行或 NUL 控制字符".to_string());
            }
            let mut args = Vec::new();
            if let Some(value) = object.get("args")
                && !value.is_null()
            {
                let list = value
                    .as_array()
                    .ok_or_else(|| "args 必须是字符串数组".to_string())?;
                if list.len() > 256 {
                    return Err("args 参数数量过多（最多 256 个）".to_string());
                }
                for (index, item) in list.iter().enumerate() {
                    let text = item
                        .as_str()
                        .ok_or_else(|| format!("args 第 {} 项必须是字符串", index + 1))?;
                    if text.contains('\0') {
                        return Err(format!("args 第 {} 项不能包含 NUL 字符", index + 1));
                    }
                    args.push(text.to_string());
                }
            }
            let cwd = match object.get("cwd") {
                Some(value) if !value.is_null() => {
                    let raw = value
                        .as_str()
                        .ok_or_else(|| "cwd 字段必须是字符串".to_string())?
                        .trim();
                    if raw.is_empty()
                        || raw.chars().any(char::is_control)
                        || !Path::new(raw).is_absolute()
                    {
                        return Err("cwd 必须是不含控制字符的绝对路径".to_string());
                    }
                    Some(raw.to_string())
                }
                _ => None,
            };
            let mut env = Vec::new();
            let mut seen_env = HashSet::new();
            if let Some(value) = object.get("env")
                && !value.is_null()
            {
                let map = value
                    .as_object()
                    .ok_or_else(|| "env 必须是「环境变量名: 字符串值」的对象".to_string())?;
                for (key, val) in map {
                    validate_env_var_name(key)?;
                    if !seen_env.insert(key.to_ascii_uppercase()) {
                        return Err(format!("环境变量名重复（Windows 不区分大小写）：{key}"));
                    }
                    let secret = val
                        .as_str()
                        .ok_or_else(|| format!("环境变量 {key} 的值必须是字符串"))?;
                    if secret.is_empty() {
                        return Err(format!("环境变量 {key} 的值不能为空（如需删除请移除该项）"));
                    }
                    if secret.len() > MAX_IMPORT_SECRET_BYTES {
                        return Err(format!(
                            "环境变量 {key} 的值超过 {} 字节上限",
                            MAX_IMPORT_SECRET_BYTES
                        ));
                    }
                    env.push((key.clone(), secret.to_string()));
                }
            }
            Ok(ImportedMcpServer {
                name,
                kind: McpTransportKind::Stdio,
                enabled,
                command: command.to_string(),
                args,
                cwd,
                env,
                endpoint: String::new(),
                bearer_token: String::new(),
            })
        }
        McpTransportKind::Http => {
            let url = url_str
                .filter(|u| !u.is_empty())
                .ok_or_else(|| "Streamable HTTP 服务缺少非空 url".to_string())?;
            let endpoint = validate_http_url(url)?;
            let bearer_token = match object.get("headers") {
                Some(value) if !value.is_null() => {
                    let headers = value
                        .as_object()
                        .ok_or_else(|| "headers 必须是对象".to_string())?;
                    extract_bearer(headers)?
                }
                _ => String::new(),
            };
            Ok(ImportedMcpServer {
                name,
                kind: McpTransportKind::Http,
                enabled,
                command: String::new(),
                args: Vec::new(),
                cwd: None,
                env: Vec::new(),
                endpoint,
                bearer_token,
            })
        }
    }
}

/// Parse a pasted MCP JSON document without executing, saving or networking.
/// Individual invalid entries are reported in `issues` (without echoing secret
/// values) while valid siblings are still selectable in `servers`. Malformed
/// JSON, non-object roots or missing/duplicate `mcpServers` return `Err`.
pub fn parse_mcp_servers_json(input: &str) -> Result<McpImportOutcome, String> {
    if input.trim().is_empty() {
        return Err("请粘贴包含 mcpServers 的 JSON 配置".to_string());
    }
    if input.len() > MAX_IMPORT_JSON_BYTES {
        return Err(format!(
            "JSON 内容过大（上限 {} KB）",
            MAX_IMPORT_JSON_BYTES / 1024
        ));
    }
    let root: RootServers =
        serde_json::from_str(input).map_err(|error| json_error_message(&error))?;
    let entries: Vec<(String, Value)> = if let Some(pairs) = root.wrapped {
        pairs.0
    } else if !root.top.is_empty() && root.top.iter().all(|(_, value)| value.is_object()) {
        root.top
    } else {
        return Err(
            "未找到 mcpServers 对象，请粘贴形如 {\"mcpServers\": {...}} 的配置".to_string(),
        );
    };
    if entries.is_empty() {
        return Err("mcpServers 中没有可导入的服务".to_string());
    }

    let mut outcome = McpImportOutcome::default();
    let mut seen_names = HashSet::new();
    for (raw_name, value) in entries {
        let display_name = {
            let cleaned = clean_label(raw_name.trim(), 64);
            if cleaned.is_empty() {
                "<未命名>".to_string()
            } else {
                cleaned
            }
        };
        let key = raw_name.trim().to_ascii_lowercase();
        if !key.is_empty() && !seen_names.insert(key) {
            outcome.issues.push(McpImportIssue {
                server_name: display_name.clone(),
                message: format!("服务名重复（不区分大小写）：{display_name}"),
            });
            continue;
        }
        match parse_entry(&raw_name, &value) {
            Ok(server) => outcome.servers.push(server),
            Err(message) => outcome.issues.push(McpImportIssue {
                server_name: display_name,
                message,
            }),
        }
    }
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mixed_stdio_and_http_with_bearer_and_preserves_argv() {
        let json = r#"{
          "mcpServers": {
            "local-fs": {
              "command": "npx",
              "args": ["-y", "@modelcontextprotocol/server-filesystem", "D:\\my dir", "", "引号\"内", "中文"],
              "cwd": "D:\\work dir",
              "env": {"API_TOKEN": "super-secret-env-value", "REGION": "cn"}
            },
            "remote": {
              "type": "http",
              "url": "https://example.com/mcp",
              "headers": {"Authorization": "Bearer tok-secret-bearer-123"}
            }
          }
        }"#;
        let outcome = parse_mcp_servers_json(json).unwrap();
        assert!(outcome.issues.is_empty(), "{:?}", outcome.issues);
        assert_eq!(outcome.servers.len(), 2);
        let stdio = &outcome.servers[0];
        assert_eq!(stdio.kind, McpTransportKind::Stdio);
        assert_eq!(stdio.command, "npx");
        assert_eq!(
            stdio.args,
            vec![
                "-y",
                "@modelcontextprotocol/server-filesystem",
                "D:\\my dir",
                "",
                "引号\"内",
                "中文"
            ]
        );
        assert_eq!(stdio.cwd.as_deref(), Some("D:\\work dir"));
        assert_eq!(stdio.env.len(), 2);
        let http = &outcome.servers[1];
        assert_eq!(http.kind, McpTransportKind::Http);
        assert_eq!(http.endpoint, "https://example.com/mcp");
        assert_eq!(http.bearer_token, "tok-secret-bearer-123");

        // Debug of ImportedMcpServer must never leak secrets.
        let dbg = format!("{stdio:?} {http:?}");
        assert!(!dbg.contains("super-secret-env-value"));
        assert!(!dbg.contains("tok-secret-bearer-123"));
    }

    #[test]
    fn rejects_sse_unknown_transport_basic_auth_and_custom_headers_without_echoing_secrets() {
        let json = r#"{
          "mcpServers": {
            "old-sse": {"type": "sse", "url": "https://example.com/sse"},
            "weird": {"type": "websocket", "url": "wss://example.com"},
            "basic": {"url": "https://example.com/mcp", "headers": {"Authorization": "Basic secret-basic-password"}},
            "hdr": {"url": "https://example.com/mcp", "headers": {"X-Api-Key": "super-secret-header-value"}},
            "both": {"command": "npx", "url": "https://example.com/mcp"}
          }
        }"#;
        let outcome = parse_mcp_servers_json(json).unwrap();
        assert!(outcome.servers.is_empty());
        assert_eq!(outcome.issues.len(), 5);
        let joined: String = outcome
            .issues
            .iter()
            .map(|issue| format!("{}: {}", issue.server_name, issue.message))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("SSE"));
        assert!(joined.contains("未知传输类型"));
        assert!(joined.contains("Bearer"));
        assert!(joined.contains("X-Api-Key"));
        assert!(joined.contains("command 和 url"));
        assert!(!joined.contains("secret-basic-password"));
        assert!(!joined.contains("super-secret-header-value"));
    }

    #[test]
    fn duplicate_server_names_and_bad_env_and_bad_json_report_cleanly() {
        let dup = r#"{"mcpServers": {
            "Dup": {"command": "python", "args": []},
            "dup": {"command": "python", "args": []}
        }}"#;
        let outcome = parse_mcp_servers_json(dup).unwrap();
        assert_eq!(outcome.servers.len(), 1);
        assert_eq!(outcome.issues.len(), 1);
        assert!(outcome.issues[0].message.contains("重复"));

        let bad_env = r#"{"mcpServers": {
            "ok": {"command": "uvx", "env": {"FOO": "a", "foo": "b"}},
            "nonstring": {"command": "uvx", "env": {"SECRET_NUM": 123456}},
            "emptyval": {"command": "uvx", "env": {"SECRET_EMPTY": ""}},
            "badarg": {"command": "python", "args": [42]},
            "relcwd": {"command": "python", "cwd": "relative/dir"}
        }}"#;
        let outcome = parse_mcp_servers_json(bad_env).unwrap();
        assert!(outcome.servers.is_empty());
        assert_eq!(outcome.issues.len(), 5);
        let joined = outcome
            .issues
            .iter()
            .map(|i| i.message.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!joined.contains("123456"));

        assert!(parse_mcp_servers_json("{not json with secret-token-xyz").is_err());
        let err = parse_mcp_servers_json("{\"mcpServers\": {\"a\": ").unwrap_err();
        assert!(!err.contains("secret-token-xyz"));
        assert!(parse_mcp_servers_json("[1,2,3]").is_err());
        assert!(parse_mcp_servers_json("{}").is_err());
    }

    #[test]
    fn bare_map_and_single_server_are_supported() {
        let bare = r#"{"solo": {"command": "python", "args": ["-u", "server.py"]}}"#;
        let outcome = parse_mcp_servers_json(bare).unwrap();
        assert_eq!(outcome.servers.len(), 1);
        assert_eq!(outcome.servers[0].name, "solo");
        assert_eq!(outcome.servers[0].args, vec!["-u", "server.py"]);
    }
}
