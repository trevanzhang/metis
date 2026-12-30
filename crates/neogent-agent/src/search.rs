//! Search abstraction and an MCP-backed adapter (for an authorized
//! `web_search` tool, e.g. Magpie). When no search service is connected the
//! adapter reports an explicit "not connected" degradation instead of
//! silently pretending to search.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use neogent_core::contracts::{SearchQuery, SearchResultItem};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::mcp::{McpService, McpServiceError, mcp_content_to_text};
use crate::redact::summarize_text;

/// Timeout and cancellation context for a search call.
#[derive(Debug, Clone)]
pub struct SearchOptions {
    pub timeout: Duration,
    pub cancel: CancellationToken,
}

impl Default for SearchOptions {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(20),
            cancel: CancellationToken::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SearchError {
    /// No search service is connected, or the authorized search tool is not
    /// in the current catalog.
    #[error("unavailable: {message}")]
    Unavailable { message: String },
    #[error("search authentication failed")]
    AuthFailed,
    #[error("search timed out")]
    Timeout,
    #[error("search cancelled")]
    Cancelled,
    #[error("search upstream error: {message}")]
    Upstream { message: String },
}

impl SearchError {
    /// Stable, user-facing degradation message (never includes raw query).
    pub fn user_message(&self) -> String {
        match self {
            SearchError::Unavailable { message } => message.clone(),
            SearchError::AuthFailed => "搜索服务鉴权失败，请检查授权配置后重试。".to_string(),
            SearchError::Timeout => "搜索超时，结果未知，请稍后重试。".to_string(),
            SearchError::Cancelled => "搜索已取消。".to_string(),
            SearchError::Upstream { message } => format!("搜索服务返回错误：{message}"),
        }
    }
}

#[async_trait]
pub trait SearchProvider: Send + Sync {
    async fn search(
        &self,
        query: SearchQuery,
        options: SearchOptions,
    ) -> Result<Vec<SearchResultItem>, SearchError>;
}

/// Default provider used when nothing is configured: always returns an
/// explicit, human-readable "not connected" signal.
#[derive(Debug, Clone, Default)]
pub struct DisconnectedSearchProvider {
    message: Option<String>,
}

impl DisconnectedSearchProvider {
    pub fn new() -> Self {
        Self { message: None }
    }

    pub fn with_message(message: impl Into<String>) -> Self {
        Self {
            message: Some(message.into()),
        }
    }
}

#[async_trait]
impl SearchProvider for DisconnectedSearchProvider {
    async fn search(
        &self,
        _query: SearchQuery,
        options: SearchOptions,
    ) -> Result<Vec<SearchResultItem>, SearchError> {
        if options.cancel.is_cancelled() {
            return Err(SearchError::Cancelled);
        }
        Err(SearchError::Unavailable {
            message: self.message.clone().unwrap_or_else(|| {
                "未连接搜索服务：请先在设置中连接并授权 MCP 搜索工具（web_search）再使用联网搜索。"
                    .to_string()
            }),
        })
    }
}

/// Adapter that performs searches through an authorized MCP tool
/// (`web_search`) managed by [`McpService`].
#[derive(Clone)]
pub struct McpSearchProvider {
    service: Arc<McpService>,
    server_name: Option<String>,
    tool_name: String,
}

impl McpSearchProvider {
    pub fn new(service: Arc<McpService>) -> Self {
        Self {
            service,
            server_name: None,
            tool_name: "web_search".to_string(),
        }
    }

    pub fn with_server(mut self, server_name: impl Into<String>) -> Self {
        self.server_name = Some(server_name.into());
        self
    }

    pub fn with_tool_name(mut self, tool_name: impl Into<String>) -> Self {
        self.tool_name = tool_name.into();
        self
    }
}

#[async_trait]
impl SearchProvider for McpSearchProvider {
    async fn search(
        &self,
        query: SearchQuery,
        options: SearchOptions,
    ) -> Result<Vec<SearchResultItem>, SearchError> {
        if options.cancel.is_cancelled() {
            return Err(SearchError::Cancelled);
        }
        let max_results = query.max_results.max(1);
        let args = serde_json::json!({
            "query": query.query,
            "max_results": max_results,
        });
        let result = self
            .service
            .call_authorized_tool(
                self.server_name.as_deref(),
                &self.tool_name,
                args,
                options.timeout,
                options.cancel.clone(),
            )
            .await
            .map_err(map_service_error)?;

        if result.is_error {
            let text = mcp_content_to_text(&result.content);
            return Err(SearchError::Upstream {
                message: summarize_text(&text, 160),
            });
        }
        let text = mcp_content_to_text(&result.content);
        let fallback_source = self
            .server_name
            .clone()
            .unwrap_or_else(|| "magpie".to_string());
        parse_search_results(&text, max_results, &fallback_source)
    }
}

fn map_service_error(err: McpServiceError) -> SearchError {
    match err {
        McpServiceError::NotConnected => SearchError::Unavailable {
            message: "未连接搜索服务：当前没有活动的 MCP 连接。".to_string(),
        },
        McpServiceError::NotAuthorized { tool } => SearchError::Unavailable {
            message: format!(
                "搜索工具 '{tool}' 未连接或未获授权：请在工具白名单中允许该搜索工具。"
            ),
        },
        McpServiceError::AuthFailed => SearchError::AuthFailed,
        McpServiceError::CancelledBeforeDispatch | McpServiceError::CancelledAfterDispatch => {
            SearchError::Cancelled
        }
        McpServiceError::TimeoutAfterDispatch => SearchError::Timeout,
        McpServiceError::ConnectionLost { message } => SearchError::Upstream {
            message: format!("连接中断：{message}"),
        },
        McpServiceError::Failed { message } => SearchError::Upstream { message },
    }
}

/// Parse the textual tool result of an MCP search tool into normalized items.
///
/// Accepts:
/// - a JSON object with `results` / `items` / `data` array,
/// - a bare JSON array of result objects,
/// - plain text lines formatted as `Title | URL | Snippet`.
pub fn parse_search_results(
    text: &str,
    max_results: usize,
    default_source: &str,
) -> Result<Vec<SearchResultItem>, SearchError> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }

    if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
        let items = value
            .as_array()
            .cloned()
            .or_else(|| value.get("results").and_then(Value::as_array).cloned())
            .or_else(|| value.get("items").and_then(Value::as_array).cloned())
            .or_else(|| value.get("data").and_then(Value::as_array).cloned());
        return match items {
            Some(array) => Ok(array
                .iter()
                .filter_map(|entry| parse_json_item(entry, default_source))
                .take(max_results)
                .collect()),
            None => Err(SearchError::Upstream {
                message: "搜索结果 JSON 缺少结果数组".to_string(),
            }),
        };
    }

    // Plain-text fallback: "Title | URL | Snippet" per line.
    let mut results = Vec::new();
    for line in trimmed.lines() {
        if results.len() >= max_results {
            break;
        }
        let parts: Vec<&str> = line.split('|').map(str::trim).collect();
        if parts.len() >= 2 && looks_like_url(parts[1]) {
            results.push(SearchResultItem {
                title: if parts[0].is_empty() {
                    parts[1].to_string()
                } else {
                    parts[0].to_string()
                },
                url: parts[1].to_string(),
                snippet: parts.get(2).copied().unwrap_or_default().to_string(),
                source: default_source.to_string(),
            });
        }
    }
    if results.is_empty() {
        return Err(SearchError::Upstream {
            message: "搜索工具返回了无法解析的结果".to_string(),
        });
    }
    Ok(results)
}

fn parse_json_item(value: &Value, default_source: &str) -> Option<SearchResultItem> {
    let url = value
        .get("url")
        .or_else(|| value.get("link"))
        .and_then(Value::as_str)?
        .trim()
        .to_string();
    if url.is_empty() {
        return None;
    }
    let title = value
        .get("title")
        .or_else(|| value.get("name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| url.clone());
    let snippet = value
        .get("snippet")
        .or_else(|| value.get("content"))
        .or_else(|| value.get("description"))
        .or_else(|| value.get("summary"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    let source = value
        .get("source")
        .or_else(|| value.get("engine"))
        .or_else(|| value.get("provider"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| default_source.to_string());
    Some(SearchResultItem {
        title,
        url,
        snippet,
        source,
    })
}

fn looks_like_url(text: &str) -> bool {
    text.starts_with("http://") || text.starts_with("https://")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn disconnected_provider_reports_explicit_degradation() {
        let provider = DisconnectedSearchProvider::new();
        let error = provider
            .search(
                SearchQuery {
                    query: "秘密查询正文".into(),
                    max_results: 3,
                },
                SearchOptions::default(),
            )
            .await
            .unwrap_err();
        match &error {
            SearchError::Unavailable { message } => {
                assert!(message.contains("未连接搜索服务"));
                assert!(!message.contains("秘密查询正文"));
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn parses_json_search_results_and_truncates() {
        let text = r#"{
            "results": [
                {"title": "Rust", "url": "https://rust-lang.org", "snippet": "语言", "source": "example"},
                {"title": "Docs", "url": "https://doc.rust-lang.org", "content": "文档"},
                {"title": "Third", "url": "https://third.example"}
            ]
        }"#;
        let items = parse_search_results(text, 2, "magpie").unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].title, "Rust");
        assert_eq!(items[0].url, "https://rust-lang.org");
        assert_eq!(items[0].snippet, "语言");
        assert_eq!(items[0].source, "example");
        assert_eq!(items[1].snippet, "文档");
        assert_eq!(items[1].source, "magpie");
    }

    #[test]
    fn parses_bare_array_and_text_lines() {
        let items = parse_search_results(
            r#"[{"title":"A","url":"https://a.example","description":"d"}]"#,
            5,
            "mcp",
        )
        .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].snippet, "d");

        let items = parse_search_results(
            "标题一 | https://a.example | 摘要一\n标题二 | https://b.example | 摘要二",
            1,
            "mcp",
        )
        .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "标题一");

        assert!(parse_search_results("not a result", 3, "mcp").is_err());
        assert!(parse_search_results("", 3, "mcp").unwrap().is_empty());
    }
}
