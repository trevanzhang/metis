//! Lightweight model connection test.
//!
//! Sends a minimal non-streaming OpenAI-compatible chat completion request
//! (`max_tokens: 1`) and maps transport/HTTP failures to structured, user
//! readable results. The API key is never echoed in messages, logs or
//! debug output.

use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::secret::SecretString;

pub const DEFAULT_CONNECTION_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionErrorKind {
    InvalidConfig,
    Network,
    Timeout,
    Auth,
    Forbidden,
    NotFound,
    RateLimited,
    Server,
    HttpStatus,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionTestResult {
    pub ok: bool,
    pub kind: Option<ConnectionErrorKind>,
    pub http_status: Option<u16>,
    pub elapsed_ms: u64,
    pub message: String,
}

/// Outcome of querying an OpenAI-compatible `GET /models` endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FetchModelsResult {
    pub ok: bool,
    pub kind: Option<ConnectionErrorKind>,
    pub http_status: Option<u16>,
    pub elapsed_ms: u64,
    pub models: Vec<String>,
    pub message: String,
}

impl FetchModelsResult {
    fn failure(
        kind: ConnectionErrorKind,
        http_status: Option<u16>,
        elapsed_ms: u64,
        message: impl Into<String>,
    ) -> Self {
        Self {
            ok: false,
            kind: Some(kind),
            http_status,
            elapsed_ms,
            models: Vec::new(),
            message: message.into(),
        }
    }
}

impl ConnectionTestResult {
    fn failure(
        kind: ConnectionErrorKind,
        http_status: Option<u16>,
        elapsed_ms: u64,
        message: impl Into<String>,
    ) -> Self {
        Self {
            ok: false,
            kind: Some(kind),
            http_status,
            elapsed_ms,
            message: message.into(),
        }
    }
}

fn sanitize_message(raw: &str, api_key: &str, limit: usize) -> String {
    let mut text = raw.trim().replace(['\r', '\n'], " ");
    if !api_key.is_empty() {
        text = text.replace(api_key, "***");
    }
    let chars: Vec<char> = text.chars().collect();
    if chars.len() > limit {
        let mut truncated: String = chars.into_iter().take(limit).collect();
        truncated.push('…');
        truncated
    } else {
        text
    }
}

fn api_error_message(body: &str) -> Option<String> {
    let value: Value = serde_json::from_str(body).ok()?;
    value
        .get("error")
        .and_then(|error| {
            error
                .get("message")
                .and_then(Value::as_str)
                .or_else(|| error.as_str())
        })
        .or_else(|| value.get("message").and_then(Value::as_str))
        .map(str::to_string)
        .filter(|message| !message.trim().is_empty())
}

fn chat_completions_url(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    if trimmed.ends_with("/chat/completions") {
        trimmed.to_string()
    } else {
        format!("{trimmed}/chat/completions")
    }
}

fn models_list_url(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    if let Some(root) = trimmed.strip_suffix("/chat/completions") {
        format!("{root}/models")
    } else if let Some(root) = trimmed.strip_suffix("/responses") {
        format!("{root}/models")
    } else if trimmed.ends_with("/models") {
        trimmed.to_string()
    } else {
        format!("{trimmed}/models")
    }
}

const MAX_FETCHED_MODELS: usize = 500;

fn parse_models_response(body: &str) -> Result<Vec<String>, String> {
    let value: Value =
        serde_json::from_str(body).map_err(|_| "响应不是有效的 JSON 格式".to_string())?;
    let items = value
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| value.get("models").and_then(Value::as_array))
        .or_else(|| value.as_array())
        .ok_or_else(|| "响应中未包含 models/data 列表".to_string())?;
    let mut seen = std::collections::BTreeSet::new();
    for item in items {
        let id = item
            .as_str()
            .or_else(|| item.get("id").and_then(Value::as_str))
            .or_else(|| item.get("name").and_then(Value::as_str))
            .map(str::trim)
            .filter(|id| !id.is_empty());
        if let Some(id) = id {
            seen.insert(id.to_string());
            if seen.len() >= MAX_FETCHED_MODELS {
                break;
            }
        }
    }
    Ok(seen.into_iter().collect())
}

/// Test an OpenAI Compatible endpoint with a tiny request. Supports an
/// overall timeout as well as explicit cancellation.
pub async fn test_model_connection_cancellable(
    base_url: &str,
    model: &str,
    api_key: &str,
    timeout: Duration,
    cancel: CancellationToken,
) -> ConnectionTestResult {
    test_provider_connection_cancellable(
        base_url,
        model,
        api_key,
        "chat_completions",
        timeout,
        cancel,
    )
    .await
}

/// Generic OpenAI-compatible endpoint test. `kind` selects the payload:
/// `responses` is used if a provider only exposes `/responses`; otherwise a
/// minimal `/chat/completions` request is sent.
pub async fn test_provider_connection_cancellable(
    base_url: &str,
    model: &str,
    api_key: &str,
    kind: &str,
    timeout: Duration,
    cancel: CancellationToken,
) -> ConnectionTestResult {
    let started = Instant::now();
    let elapsed = |started: Instant| started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
    let trimmed_base = base_url.trim();
    let trimmed_model = model.trim();
    let key = SecretString::new(api_key.trim().to_string());

    if trimmed_base.is_empty()
        || !(trimmed_base.starts_with("http://") || trimmed_base.starts_with("https://"))
    {
        return ConnectionTestResult::failure(
            ConnectionErrorKind::InvalidConfig,
            None,
            elapsed(started),
            "Base URL 必须以 http:// 或 https:// 开头",
        );
    }
    if trimmed_model.is_empty() {
        return ConnectionTestResult::failure(
            ConnectionErrorKind::InvalidConfig,
            None,
            elapsed(started),
            "模型名称不能为空",
        );
    }
    if key.expose().is_empty() {
        return ConnectionTestResult::failure(
            ConnectionErrorKind::InvalidConfig,
            None,
            elapsed(started),
            "API Key 不能为空",
        );
    }

    let client = match reqwest::Client::builder().timeout(timeout).build() {
        Ok(client) => client,
        Err(error) => {
            return ConnectionTestResult::failure(
                ConnectionErrorKind::InvalidConfig,
                None,
                elapsed(started),
                format!(
                    "无法创建 HTTP 客户端：{}",
                    sanitize_message(&error.to_string(), key.expose(), 160)
                ),
            );
        }
    };

    let url = if kind == "responses" {
        let trimmed = trimmed_base.trim_end_matches('/');
        if trimmed.ends_with("/responses") {
            trimmed.to_string()
        } else {
            format!("{trimmed}/responses")
        }
    } else {
        chat_completions_url(trimmed_base)
    };
    let payload = if kind == "responses" {
        json!({
            "model": trimmed_model,
            "input": "ping",
            "max_output_tokens": 1,
            "stream": false
        })
    } else {
        json!({
            "model": trimmed_model,
            "messages": [{"role": "user", "content": "ping"}],
            "max_tokens": 1,
            "stream": false
        })
    };

    let request = client
        .post(&url)
        .bearer_auth(key.expose())
        .header("accept", "application/json")
        .json(&payload);

    let future = async {
        let response = request.send().await.map_err(|error| {
            if error.is_timeout() {
                ConnectionTestResult::failure(
                    ConnectionErrorKind::Timeout,
                    None,
                    elapsed(started),
                    format!("连接超时（{} ms）", timeout.as_millis()),
                )
            } else if error.is_connect() {
                ConnectionTestResult::failure(
                    ConnectionErrorKind::Network,
                    None,
                    elapsed(started),
                    "无法连接模型服务（网络或 DNS 失败），请检查 Base URL 与网络",
                )
            } else {
                ConnectionTestResult::failure(
                    ConnectionErrorKind::Network,
                    None,
                    elapsed(started),
                    format!(
                        "模型服务请求失败：{}",
                        sanitize_message(&error.to_string(), key.expose(), 200)
                    ),
                )
            }
        })?;
        let status = response.status();
        let status_code = status.as_u16();
        let body = response.text().await.unwrap_or_default();
        if status.is_success() {
            return Ok(ConnectionTestResult {
                ok: true,
                kind: None,
                http_status: Some(status_code),
                elapsed_ms: elapsed(started),
                message: format!("连接成功（HTTP {status_code}）"),
            });
        }
        let detail = api_error_message(&body)
            .map(|message| sanitize_message(&message, key.expose(), 200))
            .filter(|message| !message.is_empty());
        let detail_suffix = detail
            .map(|message| format!("：{message}"))
            .unwrap_or_default();
        let result = match status_code {
            401 => ConnectionTestResult::failure(
                ConnectionErrorKind::Auth,
                Some(status_code),
                elapsed(started),
                format!("鉴权失败（401）：API Key 无效或未授权{detail_suffix}"),
            ),
            403 => ConnectionTestResult::failure(
                ConnectionErrorKind::Forbidden,
                Some(status_code),
                elapsed(started),
                format!("无权访问（403）{detail_suffix}"),
            ),
            404 => ConnectionTestResult::failure(
                ConnectionErrorKind::NotFound,
                Some(status_code),
                elapsed(started),
                format!("模型或接口不存在（404）：请检查 Base URL 与模型名称{detail_suffix}"),
            ),
            429 => ConnectionTestResult::failure(
                ConnectionErrorKind::RateLimited,
                Some(status_code),
                elapsed(started),
                format!("请求被限流（429）{detail_suffix}"),
            ),
            500..=599 => ConnectionTestResult::failure(
                ConnectionErrorKind::Server,
                Some(status_code),
                elapsed(started),
                format!("模型服务异常（HTTP {status_code}）{detail_suffix}"),
            ),
            _ => ConnectionTestResult::failure(
                ConnectionErrorKind::HttpStatus,
                Some(status_code),
                elapsed(started),
                format!("模型服务返回 HTTP {status_code}{detail_suffix}"),
            ),
        };
        Err(result)
    };

    let outcome = tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(ConnectionTestResult::failure(
            ConnectionErrorKind::Cancelled,
            None,
            elapsed(started),
            "连接测试已取消",
        )),
        result = tokio::time::timeout(timeout, future) => match result {
            Ok(inner) => inner,
            Err(_) => Err(ConnectionTestResult::failure(
                ConnectionErrorKind::Timeout,
                None,
                elapsed(started),
                format!("连接超时（{} ms）", timeout.as_millis()),
            )),
        },
    };
    match outcome {
        Ok(result) => result,
        Err(result) => result,
    }
}

/// Test an OpenAI Compatible model endpoint with the default 15s timeout.
pub async fn test_model_connection(
    base_url: &str,
    model: &str,
    api_key: &str,
) -> ConnectionTestResult {
    test_model_connection_cancellable(
        base_url,
        model,
        api_key,
        DEFAULT_CONNECTION_TIMEOUT,
        CancellationToken::new(),
    )
    .await
}

/// Fetch available model IDs from an OpenAI-compatible `GET /models` endpoint.
///
/// The API key is optional (some local proxies do not require auth); when
/// present it is sent as a bearer token and redacted from all error messages.
pub async fn fetch_provider_models_cancellable(
    base_url: &str,
    api_key: Option<&str>,
    timeout: Duration,
    cancel: CancellationToken,
) -> FetchModelsResult {
    let started = Instant::now();
    let elapsed = |started: Instant| started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
    let trimmed_base = base_url.trim();
    let key = SecretString::new(api_key.unwrap_or("").trim().to_string());

    if trimmed_base.is_empty()
        || !(trimmed_base.starts_with("http://") || trimmed_base.starts_with("https://"))
    {
        return FetchModelsResult::failure(
            ConnectionErrorKind::InvalidConfig,
            None,
            elapsed(started),
            "Base URL 必须以 http:// 或 https:// 开头",
        );
    }

    let client = match reqwest::Client::builder().timeout(timeout).build() {
        Ok(client) => client,
        Err(error) => {
            return FetchModelsResult::failure(
                ConnectionErrorKind::InvalidConfig,
                None,
                elapsed(started),
                format!(
                    "无法创建 HTTP 客户端：{}",
                    sanitize_message(&error.to_string(), key.expose(), 160)
                ),
            );
        }
    };

    let url = models_list_url(trimmed_base);
    let mut request = client.get(&url).header("accept", "application/json");
    if !key.expose().is_empty() {
        request = request.bearer_auth(key.expose());
    }

    let future = async {
        let response = request.send().await.map_err(|error| {
            if error.is_timeout() {
                FetchModelsResult::failure(
                    ConnectionErrorKind::Timeout,
                    None,
                    elapsed(started),
                    format!("拉取模型超时（{} ms）", timeout.as_millis()),
                )
            } else if error.is_connect() {
                FetchModelsResult::failure(
                    ConnectionErrorKind::Network,
                    None,
                    elapsed(started),
                    "无法连接服务商拉取模型列表，请检查 Base URL 与网络",
                )
            } else {
                FetchModelsResult::failure(
                    ConnectionErrorKind::Network,
                    None,
                    elapsed(started),
                    format!(
                        "拉取模型失败：{}",
                        sanitize_message(&error.to_string(), key.expose(), 200)
                    ),
                )
            }
        })?;
        let status = response.status();
        let status_code = status.as_u16();
        let body = response.text().await.unwrap_or_default();
        if status.is_success() {
            return match parse_models_response(&body) {
                Ok(models) if !models.is_empty() => Ok(FetchModelsResult {
                    ok: true,
                    kind: None,
                    http_status: Some(status_code),
                    elapsed_ms: elapsed(started),
                    message: format!("已拉取 {} 个模型，点击即可添加", models.len()),
                    models,
                }),
                Ok(_) => Err(FetchModelsResult::failure(
                    ConnectionErrorKind::NotFound,
                    Some(status_code),
                    elapsed(started),
                    "服务商返回了空的模型列表，请手动输入模型 ID",
                )),
                Err(reason) => Err(FetchModelsResult::failure(
                    ConnectionErrorKind::HttpStatus,
                    Some(status_code),
                    elapsed(started),
                    format!("服务商不支持标准 /models 格式（{reason}），请手动输入模型 ID"),
                )),
            };
        }
        let detail = api_error_message(&body)
            .map(|message| sanitize_message(&message, key.expose(), 200))
            .filter(|message| !message.is_empty());
        let detail_suffix = detail
            .map(|message| format!("：{message}"))
            .unwrap_or_default();
        let result = match status_code {
            401 => FetchModelsResult::failure(
                ConnectionErrorKind::Auth,
                Some(status_code),
                elapsed(started),
                format!("鉴权失败（401）：请先填写有效的 API Key{detail_suffix}"),
            ),
            403 => FetchModelsResult::failure(
                ConnectionErrorKind::Forbidden,
                Some(status_code),
                elapsed(started),
                format!("无权拉取模型列表（403），可手动输入模型 ID{detail_suffix}"),
            ),
            404 => FetchModelsResult::failure(
                ConnectionErrorKind::NotFound,
                Some(status_code),
                elapsed(started),
                format!("该服务商未提供 /models 接口（404），请手动输入模型 ID{detail_suffix}"),
            ),
            429 => FetchModelsResult::failure(
                ConnectionErrorKind::RateLimited,
                Some(status_code),
                elapsed(started),
                format!("请求被限流（429）{detail_suffix}"),
            ),
            500..=599 => FetchModelsResult::failure(
                ConnectionErrorKind::Server,
                Some(status_code),
                elapsed(started),
                format!("服务商异常（HTTP {status_code}）{detail_suffix}"),
            ),
            _ => FetchModelsResult::failure(
                ConnectionErrorKind::HttpStatus,
                Some(status_code),
                elapsed(started),
                format!("拉取模型失败（HTTP {status_code}），可手动输入模型 ID{detail_suffix}"),
            ),
        };
        Err(result)
    };

    let outcome = tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(FetchModelsResult::failure(
            ConnectionErrorKind::Cancelled,
            None,
            elapsed(started),
            "拉取模型已取消",
        )),
        result = tokio::time::timeout(timeout, future) => match result {
            Ok(inner) => inner,
            Err(_) => Err(FetchModelsResult::failure(
                ConnectionErrorKind::Timeout,
                None,
                elapsed(started),
                format!("拉取模型超时（{} ms）", timeout.as_millis()),
            )),
        },
    };
    match outcome {
        Ok(result) => result,
        Err(result) => result,
    }
}

/// Fetch available model IDs with the default 15s timeout.
pub async fn fetch_provider_models(base_url: &str, api_key: Option<&str>) -> FetchModelsResult {
    fetch_provider_models_cancellable(
        base_url,
        api_key,
        DEFAULT_CONNECTION_TIMEOUT,
        CancellationToken::new(),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_normalization_keeps_explicit_chat_completions_suffix() {
        assert_eq!(
            chat_completions_url("https://api.example.com/v1/"),
            "https://api.example.com/v1/chat/completions"
        );
        assert_eq!(
            chat_completions_url("https://api.example.com/v1/chat/completions"),
            "https://api.example.com/v1/chat/completions"
        );
    }

    #[test]
    fn sanitize_message_redacts_key_and_truncates_multiline_body() {
        let sanitized =
            sanitize_message("bad key sk-secret-123\nplease retry", "sk-secret-123", 12);
        assert!(!sanitized.contains("sk-secret-123"));
        assert!(sanitized.contains("***"));
        assert!(!sanitized.contains('\n'));
        assert!(sanitized.chars().count() <= 13);
    }

    #[test]
    fn invalid_config_is_reported_without_network() {
        let result = futures::executor::block_on(test_model_connection("ftp://bad", "m", "k"));
        assert!(!result.ok);
        assert_eq!(result.kind, Some(ConnectionErrorKind::InvalidConfig));
    }

    #[test]
    fn models_url_and_payload_parsing_cover_common_provider_shapes() {
        assert_eq!(
            models_list_url("https://api.example.com/v1/"),
            "https://api.example.com/v1/models"
        );
        assert_eq!(
            models_list_url("https://api.example.com/v1/chat/completions"),
            "https://api.example.com/v1/models"
        );
        assert_eq!(
            models_list_url("https://api.example.com/v1/responses"),
            "https://api.example.com/v1/models"
        );
        assert_eq!(
            models_list_url("https://api.example.com/v1/models"),
            "https://api.example.com/v1/models"
        );

        let openai_body = r#"{"object":"list","data":[{"id":"gpt-4.1"},{"id":"deepseek-v4.1-flash"},{"id":"gpt-4.1"}]}"#;
        assert_eq!(
            parse_models_response(openai_body).unwrap(),
            vec!["deepseek-v4.1-flash".to_string(), "gpt-4.1".to_string()]
        );

        let array_body = r#"["claude-sonnet-4", "  ", "qwen-plus"]"#;
        assert_eq!(
            parse_models_response(array_body).unwrap(),
            vec!["claude-sonnet-4".to_string(), "qwen-plus".to_string()]
        );

        let invalid = futures::executor::block_on(fetch_provider_models("ftp://bad", None));
        assert!(!invalid.ok);
        assert_eq!(invalid.kind, Some(ConnectionErrorKind::InvalidConfig));
    }
}
