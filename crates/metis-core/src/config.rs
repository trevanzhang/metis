//! User-facing `config.toml` model.
//!
//! The configuration stores only non-sensitive model settings, hotkey
//! choices, MCP server endpoints/commands, allowed tool names, and credential
//! *references*. Plaintext API keys and MCP tokens never belong in this file:
//! they live in the Windows Credential Manager and are referenced by name.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::contracts::{AccessMode, AppPaths};

pub const CURRENT_CONFIG_SCHEMA_VERSION: u32 = 1;
pub const DEFAULT_HOTKEY: &str = "Alt+Shift+X";
pub const ALTERNATE_HOTKEYS: &[&str] = &["Ctrl+Alt+Space", "Win+Shift+X"];

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ModelConfig {
    /// OpenAI-compatible endpoint or provider base URL (non-secret).
    pub endpoint: String,
    /// Model identifier, for example `qwen-plus` or `gpt-4.1`.
    pub model_name: String,
    /// Name of the credential entry holding the API key. Never the key itself.
    pub credential_ref: Option<String>,
    /// Optional explicit vision capability override for this model. `Some(false)`
    /// marks a known text-only model, `Some(true)` marks known vision support,
    /// and `None` keeps the compatible-service default (attempt and learn from an
    /// explicit provider rejection).
    pub image_input: Option<bool>,
}

impl ModelConfig {
    pub fn is_configured(&self) -> bool {
        !self.endpoint.trim().is_empty() && !self.model_name.trim().is_empty()
    }
}

/// A named OpenAI-compatible provider entry holding one shared endpoint,
/// one credential reference, and any number of selectable model IDs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ModelProviderConfig {
    /// Stable provider identifier (unique, case-insensitive).
    pub id: String,
    /// Optional human-readable label (falls back to host or `id`).
    pub name: String,
    /// OpenAI-compatible endpoint or provider base URL (non-secret).
    pub endpoint: String,
    /// Name of the credential entry holding this provider's API key.
    pub credential_ref: Option<String>,
    /// Ordered, deduplicated model IDs available under this provider.
    pub models: Vec<String>,
    /// Explicit vision capability override for the models under this provider.
    /// `None` attempts image input on unknown compatible services and remembers
    /// an explicit provider rejection; see `ModelConfig::image_input`.
    pub image_input: Option<bool>,
}

impl ModelProviderConfig {
    pub fn display_name(&self) -> String {
        let trimmed = self.name.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
        default_provider_display_name(&self.endpoint, &self.id)
    }

    pub fn is_configured(&self) -> bool {
        // A prefilled Go model must not become active until the user adds a key.
        let endpoint = self.endpoint.trim();
        !endpoint.is_empty()
            && (endpoint.trim_end_matches('/') != OPENCODE_GO_URL || self.credential_ref.is_some())
            && self.models.iter().any(|model| !model.trim().is_empty())
    }
}

/// Pointer to the currently active `(provider_id, model_name)` pair.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ActiveModelRef {
    pub provider_id: String,
    pub model_name: String,
}

/// Fully resolved active model combining provider connection info and model ID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedModel {
    pub provider_id: String,
    pub provider_name: String,
    pub endpoint: String,
    pub model_name: String,
    pub credential_ref: Option<String>,
    pub image_input: Option<bool>,
}

/// Derive a concise, readable provider label from an endpoint URL when the user
/// has not assigned a custom name.
pub fn default_provider_display_name(endpoint: &str, fallback_id: &str) -> String {
    let trimmed = endpoint.trim();
    if let Some(after_scheme) = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
    {
        let host_port = after_scheme
            .split(['/', '?', '#'])
            .next()
            .unwrap_or("")
            .trim();
        if !host_port.is_empty() {
            return host_port.to_string();
        }
    }
    let fallback = fallback_id.trim();
    if !fallback.is_empty() {
        fallback.to_string()
    } else {
        "默认服务商".to_string()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HotkeyConfig {
    /// Primary activation shortcut. Defaults to `Alt+Shift+X`.
    pub primary: String,
    /// Fallback shortcuts, for example when `Alt+Shift` switches the Windows
    /// input language.
    pub alternatives: Vec<String>,
}

impl Default for HotkeyConfig {
    fn default() -> Self {
        Self {
            primary: DEFAULT_HOTKEY.to_string(),
            alternatives: ALTERNATE_HOTKEYS
                .iter()
                .map(|value| (*value).to_string())
                .collect(),
        }
    }
}

/// Explicit transport selector for [`McpServerConfig`]. Legacy TOML files
/// omit this field; [`McpServerConfig::transport_kind`] infers the active kind
/// without ever executing a leftover `command` on an HTTP entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpTransportKind {
    #[default]
    Http,
    Stdio,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct McpServerConfig {
    pub name: String,
    /// Explicit transport kind written by the app; `None` in legacy configs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<McpTransportKind>,
    /// Non-secret HTTP endpoint. Secret-bearing URLs should be stored in the
    /// credential manager and referenced via `credential_ref`.
    pub endpoint: Option<String>,
    /// Program (bare name on PATH, `.cmd`/`.bat` shim or executable path) used
    /// for a local stdio MCP server. Never combined with `endpoint` when
    /// `transport` is explicitly set.
    pub command: Option<String>,
    /// Exact argv vector passed to the stdio child (no shell splitting; empty
    /// strings, quotes, spaces and Unicode are preserved verbatim).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Optional absolute working directory for a stdio child.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Environment variable name -> Windows Credential Manager target.
    /// Plaintext values never appear in `config.toml`.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub env_refs: std::collections::BTreeMap<String, String>,
    /// Credential manager identifier for this server's HTTP bearer token.
    pub credential_ref: Option<String>,
    /// Explicit tool allowlist; unlisted tools are never exposed to the model.
    pub allowed_tools: Vec<String>,
    pub enabled: bool,
}

impl Default for McpServerConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            transport: None,
            endpoint: None,
            command: None,
            args: Vec::new(),
            cwd: None,
            env_refs: std::collections::BTreeMap::new(),
            credential_ref: None,
            allowed_tools: Vec::new(),
            enabled: true,
        }
    }
}

impl McpServerConfig {
    pub fn allows_tool(&self, tool_name: &str) -> bool {
        self.enabled && self.allowed_tools.iter().any(|tool| tool == tool_name)
    }

    /// Active transport: explicit `transport` wins; legacy configs prefer a
    /// non-empty `endpoint` (HTTP) so stale `command` fields never execute.
    pub fn transport_kind(&self) -> McpTransportKind {
        if let Some(kind) = self.transport {
            return kind;
        }
        if self
            .endpoint
            .as_deref()
            .is_some_and(|endpoint| !endpoint.trim().is_empty())
        {
            return McpTransportKind::Http;
        }
        if self
            .command
            .as_deref()
            .is_some_and(|command| !command.trim().is_empty())
        {
            return McpTransportKind::Stdio;
        }
        McpTransportKind::Http
    }
}

/// Shared MCP server name validation (backend settings + JSON import).
pub fn validate_mcp_server_name(name: &str) -> Result<(), String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("请填写 MCP 服务器名".to_string());
    }
    if name.chars().count() > 64 {
        return Err("MCP 服务器名过长（最多 64 个字符）".to_string());
    }
    if name.eq_ignore_ascii_case("builtin") {
        return Err("MCP 服务器名不能使用保留名 builtin".to_string());
    }
    if name.contains("__") {
        return Err("MCP 服务器名不能包含双下划线 __".to_string());
    }
    if name.chars().any(|ch| ch.is_control() || ch.is_whitespace())
        || !name
            .chars()
            .all(|ch| ch.is_alphanumeric() || matches!(ch, '-' | '_' | '.'))
    {
        return Err(
            "MCP 服务器名只能包含字母、数字、连字符、下划线和点，不能包含空白或特殊字符"
                .to_string(),
        );
    }
    Ok(())
}

/// Validate a Windows environment variable name (`=` and NUL/control chars are
/// never allowed; surrounding whitespace is rejected).
pub fn validate_env_var_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("环境变量名不能为空".to_string());
    }
    if name.len() > 128 {
        return Err("环境变量名过长（最多 128 字节）".to_string());
    }
    if name.trim() != name {
        return Err(format!("环境变量名不能包含首尾空白：{name}"));
    }
    if name
        .chars()
        .any(|ch| ch == '=' || ch.is_control() || ch.is_whitespace())
    {
        return Err(format!("环境变量名不能包含等号、空白或控制字符：{name}"));
    }
    Ok(())
}

/// Canonical trust key prefix in `app_state` (single JSON map under
/// `MCP_TRUST_STORE_KEY`).
pub const MCP_TRUST_STORE_KEY: &str = "mcp_stdio_trust_map";

/// Non-reversible SHA-256 fingerprint of a stdio execution configuration:
/// program, exact argv, working directory, sorted env variable names and env
/// values (hashed in memory only; plaintext secrets never enter the digest or
/// logs). Changing any of these invalidates previously granted trust.
pub fn mcp_execution_fingerprint(
    server: &McpServerConfig,
    env_values: &[(String, String)],
) -> String {
    let mut env_pairs: Vec<(String, &str)> = env_values
        .iter()
        .map(|(key, value)| (key.to_ascii_uppercase(), value.as_str()))
        .collect();
    env_pairs.sort_by(|a, b| a.0.cmp(&b.0));

    let mut framed = Vec::new();
    let push_frame = |buf: &mut Vec<u8>, bytes: &[u8]| {
        buf.extend_from_slice(bytes.len().to_string().as_bytes());
        buf.push(b':');
        buf.extend_from_slice(bytes);
        buf.push(b'|');
    };
    push_frame(&mut framed, b"metis-mcp-stdio-trust-v1");
    push_frame(
        &mut framed,
        server.name.trim().to_ascii_lowercase().as_bytes(),
    );
    push_frame(
        &mut framed,
        server.command.as_deref().unwrap_or("").trim().as_bytes(),
    );
    for arg in &server.args {
        push_frame(&mut framed, arg.as_bytes());
    }
    push_frame(
        &mut framed,
        server
            .cwd
            .as_deref()
            .unwrap_or("")
            .trim()
            .replace('/', "\\")
            .as_bytes(),
    );
    for (key, value) in env_pairs {
        push_frame(&mut framed, key.as_bytes());
        push_frame(&mut framed, value.as_bytes());
    }
    sha256_hex(&framed)
}

/// Minimal pure-Rust SHA-256 (FIPS 180-4) used only for local execution
/// fingerprints so no new crate dependency is needed.
pub fn sha256_hex(input: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let mut data = input.to_vec();
    let bit_len = (input.len() as u64).wrapping_mul(8);
    data.push(0x80);
    while data.len() % 64 != 56 {
        data.push(0);
    }
    data.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in data.chunks_exact(64) {
        let mut w = [0u32; 64];
        for (i, word) in chunk.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
    let mut out = String::with_capacity(64);
    for word in h {
        out.push_str(&format!("{word:08x}"));
    }
    out
}

/// Top-level persisted application configuration (`~/.metis/config.toml`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AppConfig {
    pub schema_version: u32,
    pub model: ModelConfig,
    /// Configured model providers (each with its own endpoint, credential_ref
    /// and list of models). Empty in legacy single-model configs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub model_providers: Vec<ModelProviderConfig>,
    /// Active `(provider_id, model_name)` selection when `model_providers` is
    /// populated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_model: Option<ActiveModelRef>,
    pub hotkey: HotkeyConfig,
    pub mcp_servers: Vec<McpServerConfig>,
    /// Default access mode for builtin file/shell tools. Missing in legacy
    /// config files, which deserialize as `Restricted`.
    #[serde(default)]
    pub access_mode: AccessMode,
    /// Case-insensitive names of skills disabled by the user. Discovered skills
    /// are enabled by default; disabled skills are excluded from the prompt and
    /// slash menus.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disabled_skills: Vec<String>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            schema_version: CURRENT_CONFIG_SCHEMA_VERSION,
            model: ModelConfig::default(),
            model_providers: Vec::new(),
            active_model: None,
            hotkey: HotkeyConfig::default(),
            mcp_servers: Vec::new(),
            access_mode: AccessMode::default(),
            disabled_skills: Vec::new(),
        }
    }
}

impl AppConfig {
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.schema_version != CURRENT_CONFIG_SCHEMA_VERSION {
            return Err(ConfigError::Validation(format!(
                "unsupported schema_version {} (expected {})",
                self.schema_version, CURRENT_CONFIG_SCHEMA_VERSION
            )));
        }
        if self.hotkey.primary.trim().is_empty() {
            return Err(ConfigError::Validation(
                "hotkey.primary must not be empty".into(),
            ));
        }
        for shortcut in &self.hotkey.alternatives {
            if shortcut.trim().is_empty() {
                return Err(ConfigError::Validation(
                    "hotkey.alternatives must not contain empty entries".into(),
                ));
            }
        }
        if let Some(credential_ref) = &self.model.credential_ref
            && credential_ref.trim().is_empty()
        {
            return Err(ConfigError::Validation(
                "model.credential_ref must not be empty when present".into(),
            ));
        }

        let mut seen_providers = std::collections::HashSet::new();
        for provider in &self.model_providers {
            let id = provider.id.trim();
            if id.is_empty() {
                return Err(ConfigError::Validation(
                    "model_providers entries must have a non-empty id".into(),
                ));
            }
            if !seen_providers.insert(id.to_ascii_lowercase()) {
                return Err(ConfigError::Validation(format!(
                    "duplicate model provider id: {id}"
                )));
            }
            if let Some(credential_ref) = &provider.credential_ref
                && credential_ref.trim().is_empty()
            {
                return Err(ConfigError::Validation(format!(
                    "model provider {id} has an empty credential_ref"
                )));
            }
            let mut seen_models = std::collections::HashSet::new();
            for model in &provider.models {
                let model = model.trim();
                if model.is_empty() {
                    return Err(ConfigError::Validation(format!(
                        "model provider {id} has an empty model entry"
                    )));
                }
                if !seen_models.insert(model.to_string()) {
                    return Err(ConfigError::Validation(format!(
                        "model provider {id} has duplicate model entry: {model}"
                    )));
                }
            }
        }
        if let Some(active) = &self.active_model {
            if active.provider_id.trim().is_empty() || active.model_name.trim().is_empty() {
                return Err(ConfigError::Validation(
                    "active_model.provider_id and active_model.model_name must not be empty".into(),
                ));
            }
            if !self.model_providers.is_empty() {
                let Some(provider) = self
                    .model_providers
                    .iter()
                    .find(|provider| provider.id == active.provider_id)
                else {
                    return Err(ConfigError::Validation(format!(
                        "active_model references unknown provider '{}'",
                        active.provider_id
                    )));
                };
                if !provider
                    .models
                    .iter()
                    .any(|model| model == &active.model_name)
                {
                    return Err(ConfigError::Validation(format!(
                        "active_model '{}' is not listed under provider '{}'",
                        active.model_name, active.provider_id
                    )));
                }
            }
        }

        let mut seen_names = std::collections::HashSet::new();
        for server in &self.mcp_servers {
            let name = server.name.trim();
            if name.is_empty() {
                return Err(ConfigError::Validation(
                    "mcp_servers entries must have a non-empty name".into(),
                ));
            }
            if !seen_names.insert(name.to_string()) {
                return Err(ConfigError::Validation(format!(
                    "duplicate MCP server name: {name}"
                )));
            }
            if let Some(credential_ref) = &server.credential_ref
                && credential_ref.trim().is_empty()
            {
                return Err(ConfigError::Validation(format!(
                    "MCP server {name} has an empty credential_ref"
                )));
            }
            if let Some(command) = &server.command
                && (command.trim().is_empty()
                    || command
                        .chars()
                        .any(|ch| ch == '\0' || ch == '\n' || ch == '\r'))
            {
                return Err(ConfigError::Validation(format!(
                    "MCP server {name} command must not be blank or contain NUL/newlines"
                )));
            }
            for arg in &server.args {
                if arg.contains('\0') {
                    return Err(ConfigError::Validation(format!(
                        "MCP server {name} arguments must not contain NUL bytes"
                    )));
                }
            }
            if let Some(cwd) = &server.cwd {
                let trimmed = cwd.trim();
                if trimmed.is_empty()
                    || trimmed.chars().any(|ch| ch.is_control())
                    || !Path::new(trimmed).is_absolute()
                {
                    return Err(ConfigError::Validation(format!(
                        "MCP server {name} cwd must be a non-empty absolute path without control characters"
                    )));
                }
            }
            let mut seen_env = std::collections::HashSet::new();
            for (key, reference) in &server.env_refs {
                validate_env_var_name(key).map_err(|error| {
                    ConfigError::Validation(format!("MCP server {name}: {error}"))
                })?;
                if !seen_env.insert(key.to_ascii_uppercase()) {
                    return Err(ConfigError::Validation(format!(
                        "MCP server {name} has duplicate environment variable (case-insensitive): {key}"
                    )));
                }
                if !reference.starts_with("metis/mcp/")
                    || reference.chars().any(|ch| ch.is_control())
                {
                    return Err(ConfigError::Validation(format!(
                        "MCP server {name} env {key} must reference an MCP credential target under metis/mcp/"
                    )));
                }
            }
            match server.transport {
                Some(McpTransportKind::Http) => {
                    if server
                        .command
                        .as_deref()
                        .is_some_and(|command| !command.trim().is_empty())
                        || !server.args.is_empty()
                        || server.cwd.is_some()
                        || !server.env_refs.is_empty()
                    {
                        return Err(ConfigError::Validation(format!(
                            "MCP server {name} uses HTTP transport and must not set command/args/cwd/env_refs"
                        )));
                    }
                    if server
                        .endpoint
                        .as_deref()
                        .is_some_and(|endpoint| endpoint.contains('\0') || endpoint.contains('\n'))
                    {
                        return Err(ConfigError::Validation(format!(
                            "MCP server {name} endpoint contains invalid characters"
                        )));
                    }
                }
                Some(McpTransportKind::Stdio) => {
                    if server
                        .command
                        .as_deref()
                        .map(str::trim)
                        .filter(|command| !command.is_empty())
                        .is_none()
                    {
                        return Err(ConfigError::Validation(format!(
                            "MCP server {name} uses stdio transport and requires a non-empty command"
                        )));
                    }
                    if server
                        .endpoint
                        .as_deref()
                        .is_some_and(|endpoint| !endpoint.trim().is_empty())
                    {
                        return Err(ConfigError::Validation(format!(
                            "MCP server {name} uses stdio transport and must not set endpoint"
                        )));
                    }
                }
                None => {}
            }
            for tool in &server.allowed_tools {
                if tool.trim().is_empty() {
                    return Err(ConfigError::Validation(format!(
                        "MCP server {name} has an empty allowed_tools entry"
                    )));
                }
            }
        }

        let mut seen_disabled_skills = std::collections::HashSet::new();
        for skill in &self.disabled_skills {
            let trimmed = skill.trim();
            if trimmed.is_empty() {
                return Err(ConfigError::Validation(
                    "disabled_skills must not contain empty entries".into(),
                ));
            }
            if !seen_disabled_skills.insert(trimmed.to_lowercase()) {
                return Err(ConfigError::Validation(format!(
                    "duplicate disabled skill entry: {trimmed}"
                )));
            }
        }
        Ok(())
    }

    /// Whether `name` appears in `disabled_skills` (trimmed, case-insensitive).
    pub fn is_skill_disabled(&self, name: &str) -> bool {
        let needle = name.trim().to_lowercase();
        if needle.is_empty() {
            return false;
        }
        self.disabled_skills
            .iter()
            .any(|entry| entry.trim().to_lowercase() == needle)
    }

    /// Effective provider list: returns `model_providers` when present, or
    /// synthesizes a single `"default"` provider from the legacy `[model]`
    /// section so existing single-model configs keep working seamlessly.
    pub fn effective_model_providers(&self) -> Vec<ModelProviderConfig> {
        if !self.model_providers.is_empty() {
            return self.model_providers.clone();
        }
        let has_legacy = !self.model.endpoint.trim().is_empty()
            || !self.model.model_name.trim().is_empty()
            || self.model.credential_ref.is_some();
        if !has_legacy {
            return Vec::new();
        }
        let models = if self.model.model_name.trim().is_empty() {
            Vec::new()
        } else {
            vec![self.model.model_name.trim().to_string()]
        };
        vec![ModelProviderConfig {
            id: "default".to_string(),
            name: default_provider_display_name(&self.model.endpoint, "default"),
            endpoint: self.model.endpoint.trim().to_string(),
            credential_ref: self.model.credential_ref.clone(),
            models,
            image_input: self.model.image_input,
        }]
    }

    /// Resolve the currently active provider + model. Falls back to the first
    /// usable `(provider, model)` entry if `active_model` is unset, or to the
    /// legacy `[model]` section when `model_providers` is empty.
    pub fn resolved_active_model(&self) -> Option<ResolvedModel> {
        let providers = self.effective_model_providers();
        if providers.is_empty() {
            return None;
        }
        if let Some(active) = &self.active_model
            && let Some(provider) = providers
                .iter()
                .find(|provider| provider.id == active.provider_id)
            && provider.is_configured()
            && provider
                .models
                .iter()
                .any(|model| model == &active.model_name)
        {
            return Some(ResolvedModel {
                provider_id: provider.id.clone(),
                provider_name: provider.display_name(),
                endpoint: provider.endpoint.trim().to_string(),
                model_name: active.model_name.clone(),
                credential_ref: provider.credential_ref.clone(),
                image_input: provider.image_input,
            });
        }
        for provider in &providers {
            if !provider.is_configured() {
                continue;
            }
            if let Some(model_name) = provider.models.iter().find(|m| !m.trim().is_empty()) {
                return Some(ResolvedModel {
                    provider_id: provider.id.clone(),
                    provider_name: provider.display_name(),
                    endpoint: provider.endpoint.trim().to_string(),
                    model_name: model_name.trim().to_string(),
                    credential_ref: provider.credential_ref.clone(),
                    image_input: provider.image_input,
                });
            }
        }
        None
    }

    /// Keep `active_model` valid against `model_providers` and mirror the
    /// active model into the legacy `[model]` section for backwards
    /// compatibility.
    pub fn sync_legacy_model_mirror(&mut self) {
        if self.model_providers.is_empty() {
            self.active_model = None;
            return;
        }
        let valid_active = self.active_model.as_ref().and_then(|active| {
            let provider = self
                .model_providers
                .iter()
                .find(|provider| provider.id == active.provider_id && provider.is_configured())?;
            if provider
                .models
                .iter()
                .any(|model| model == &active.model_name)
            {
                Some((provider.clone(), active.model_name.clone()))
            } else {
                None
            }
        });
        let chosen = valid_active.or_else(|| {
            self.model_providers
                .iter()
                .filter(|p| p.is_configured())
                .find_map(|provider| {
                    provider
                        .models
                        .first()
                        .map(|model| (provider.clone(), model.clone()))
                })
        });
        if let Some((provider, model_name)) = chosen {
            self.active_model = Some(ActiveModelRef {
                provider_id: provider.id,
                model_name: model_name.clone(),
            });
            self.model = ModelConfig {
                endpoint: provider.endpoint,
                model_name,
                credential_ref: provider.credential_ref,
                image_input: provider.image_input,
            };
        } else {
            self.active_model = None;
            if let Some(first) = self.model_providers.first() {
                self.model = ModelConfig {
                    endpoint: first.endpoint.clone(),
                    model_name: String::new(),
                    credential_ref: first.credential_ref.clone(),
                    image_input: first.image_input,
                };
            } else {
                self.model = ModelConfig::default();
            }
        }
    }

    pub fn is_model_configured(&self) -> bool {
        self.resolved_active_model().is_some()
    }

    pub fn mcp_server(&self, name: &str) -> Option<&McpServerConfig> {
        self.mcp_servers.iter().find(|server| server.name == name)
    }

    /// Returns `true` only when the server is enabled and explicitly allows
    /// the tool in its whitelist.
    pub fn is_tool_allowed(&self, server_name: &str, tool_name: &str) -> bool {
        self.mcp_server(server_name)
            .is_some_and(|server| server.allows_tool(tool_name))
    }
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("config file not found: {0}")]
    NotFound(PathBuf),
    #[error("failed to access config at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to parse config {path}: {source}")]
    Parse {
        path: PathBuf,
        #[source]
        source: Box<toml::de::Error>,
    },
    #[error("failed to serialize config: {source}")]
    Serialize {
        #[source]
        source: Box<toml::ser::Error>,
    },
    #[error("invalid config: {0}")]
    Validation(String),
}

/// Reads, validates, and atomically writes `config.toml`.
#[derive(Debug, Clone)]
pub struct ConfigStore {
    path: PathBuf,
}

impl ConfigStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn from_paths(paths: &AppPaths) -> Self {
        Self::new(paths.config_path())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Load an existing config. Missing files return [`ConfigError::NotFound`]
    /// and malformed files return [`ConfigError::Parse`] or
    /// [`ConfigError::Validation`]; nothing is overwritten.
    pub fn load(&self) -> Result<AppConfig, ConfigError> {
        load_config(&self.path)
    }

    /// Load a config, creating the default file when it does not exist yet.
    /// A corrupted existing file is reported as an error and left untouched.
    pub fn load_or_init(&self) -> Result<AppConfig, ConfigError> {
        load_or_init_config(&self.path)
    }

    /// Validate and atomically replace the config file.
    pub fn save(&self, config: &AppConfig) -> Result<(), ConfigError> {
        save_config_atomic(&self.path, config)
    }
}

pub fn load_config(path: &Path) -> Result<AppConfig, ConfigError> {
    let contents = match std::fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
            return Err(ConfigError::NotFound(path.to_path_buf()));
        }
        Err(source) => {
            return Err(ConfigError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    let config: AppConfig = toml::from_str(&contents).map_err(|source| ConfigError::Parse {
        path: path.to_path_buf(),
        source: Box::new(source),
    })?;
    config.validate()?;
    Ok(config)
}

pub const OPENCODE_GO_URL: &str = "https://opencode.ai/inference/go/openai/v1";
pub const OPENCODE_GO_MODEL: &str = "deepseek-v4.1-flash";
pub const MAGPIE_MODEL_URL: &str = "http://127.0.0.1:3425/v1";
pub const MAGPIE_MCP_URL: &str = "http://127.0.0.1:3425/mcp/magpie/hub";

// Seed only a missing file. Serde defaults and recovery must remain empty.
fn first_run_config() -> AppConfig {
    AppConfig {
        model_providers: vec![
            ModelProviderConfig {
                id: "magpie".into(),
                name: "Magpie".into(),
                endpoint: MAGPIE_MODEL_URL.into(),
                ..Default::default()
            },
            ModelProviderConfig {
                id: "opencode-go".into(),
                name: "OpenCode Go".into(),
                endpoint: OPENCODE_GO_URL.into(),
                models: vec![OPENCODE_GO_MODEL.into()],
                ..Default::default()
            },
        ],
        mcp_servers: vec![McpServerConfig {
            name: "magpie".into(),
            transport: Some(McpTransportKind::Http),
            endpoint: Some(MAGPIE_MCP_URL.into()),
            enabled: false,
            ..Default::default()
        }],
        ..Default::default()
    }
}

pub fn load_or_init_config(path: &Path) -> Result<AppConfig, ConfigError> {
    match load_config(path) {
        Ok(config) => Ok(config),
        Err(ConfigError::NotFound(_)) => {
            let config = first_run_config();
            save_config_atomic(path, &config)?;
            Ok(config)
        }
        Err(error) => Err(error),
    }
}

pub fn save_config_atomic(path: &Path, config: &AppConfig) -> Result<(), ConfigError> {
    config.validate()?;
    let contents = toml::to_string_pretty(config).map_err(|source| ConfigError::Serialize {
        source: Box::new(source),
    })?;

    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty());
    if let Some(parent) = parent {
        std::fs::create_dir_all(parent).map_err(|source| ConfigError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    let file_name = path.file_name().ok_or_else(|| {
        ConfigError::Validation(format!("config path has no file name: {}", path.display()))
    })?;

    let mut temp_name = std::ffi::OsString::from(".");
    temp_name.push(file_name);
    temp_name.push(format!(".tmp-{}", Uuid::new_v4()));
    let temp_path = match parent {
        Some(parent) => parent.join(&temp_name),
        None => PathBuf::from(&temp_name),
    };

    let write_result = (|| -> std::io::Result<()> {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)?;
        file.write_all(contents.as_bytes())?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(source) = write_result {
        let _ = std::fs::remove_file(&temp_path);
        return Err(ConfigError::Io {
            path: path.to_path_buf(),
            source,
        });
    }

    if let Err(source) = std::fs::rename(&temp_path, path) {
        let _ = std::fs::remove_file(&temp_path);
        return Err(ConfigError::Io {
            path: path.to_path_buf(),
            source,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("metis-config-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn defaults_include_hotkey_alternatives_and_no_secrets() {
        let config = AppConfig::default();
        assert_eq!(config.schema_version, CURRENT_CONFIG_SCHEMA_VERSION);
        assert_eq!(config.hotkey.primary, "Alt+Shift+X");
        assert_eq!(
            config.hotkey.alternatives,
            vec!["Ctrl+Alt+Space".to_string(), "Win+Shift+X".to_string()]
        );
        assert!(!config.is_model_configured());
        assert!(config.mcp_servers.is_empty());
        config.validate().unwrap();

        let serialized = toml::to_string_pretty(&config).unwrap();
        assert!(serialized.contains("Alt+Shift+X"));
        assert!(!serialized.to_lowercase().contains("api_key"));
        assert!(!serialized.to_lowercase().contains("secret"));
    }

    #[test]
    fn round_trips_through_atomic_io_and_overwrites_cleanly() {
        let dir = temp_dir();
        let path = dir.join("config.toml");
        let store = ConfigStore::new(&path);

        let default = store.load_or_init().unwrap();
        assert_eq!(default, first_run_config());
        assert!(path.is_file());
        assert_eq!(store.load().unwrap(), default);
        store.save(&AppConfig::default()).unwrap();
        assert_eq!(store.load_or_init().unwrap(), AppConfig::default());

        let custom = AppConfig {
            model: ModelConfig {
                endpoint: "https://example.invalid/v1".into(),
                model_name: "example-model".into(),
                credential_ref: Some("metis/model".into()),
                image_input: None,
            },
            hotkey: HotkeyConfig {
                primary: "Ctrl+Alt+Space".into(),
                alternatives: vec!["Alt+Shift+X".into()],
            },
            mcp_servers: vec![McpServerConfig {
                name: "magpie".into(),
                endpoint: Some("http://127.0.0.1:8787/mcp".into()),
                command: None,
                credential_ref: Some("metis/mcp/magpie".into()),
                allowed_tools: vec!["web_search".into(), "web_fetch".into()],
                enabled: true,
                ..McpServerConfig::default()
            }],
            ..AppConfig::default()
        };
        store.save(&custom).unwrap();
        assert_eq!(store.load().unwrap(), custom);
        assert!(custom.is_model_configured());
        assert!(custom.is_tool_allowed("magpie", "web_search"));
        assert!(!custom.is_tool_allowed("magpie", "write_file"));
        assert!(!custom.is_tool_allowed("other", "web_search"));

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("credential_ref"));
        assert!(text.contains("allowed_tools"));
        assert!(!text.contains("api_key"));

        // No temporary files should remain after overwrite.
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_config_returns_error_and_is_never_overwritten() {
        let dir = temp_dir();
        let path = dir.join("config.toml");
        let corrupt = "this is = not valid [toml";
        std::fs::write(&path, corrupt).unwrap();
        let store = ConfigStore::new(&path);
        assert!(matches!(store.load(), Err(ConfigError::Parse { .. })));
        assert!(matches!(
            store.load_or_init(),
            Err(ConfigError::Parse { .. })
        ));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), corrupt);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plaintext_secret_keys_are_rejected_as_unknown_fields() {
        let dir = temp_dir();
        let path = dir.join("config.toml");
        let text = r#"
schema_version = 1

[model]
endpoint = "https://example.invalid/v1"
model_name = "m"
api_key = "sk-plaintext-should-not-live-here"
"#;
        std::fs::write(&path, text).unwrap();
        let error = load_or_init_config(&path).unwrap_err();
        assert!(matches!(error, ConfigError::Parse { .. }));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn validation_rejects_bad_values() {
        let mut config = AppConfig::default();
        config.hotkey.primary = "   ".into();
        assert!(matches!(config.validate(), Err(ConfigError::Validation(_))));

        let config = AppConfig {
            schema_version: 999,
            ..AppConfig::default()
        };
        assert!(matches!(config.validate(), Err(ConfigError::Validation(_))));

        let server = McpServerConfig {
            name: "magpie".into(),
            endpoint: Some("http://127.0.0.1:8787/mcp".into()),
            allowed_tools: vec!["web_search".into()],
            ..McpServerConfig::default()
        };
        let config = AppConfig {
            mcp_servers: vec![server.clone(), server],
            ..AppConfig::default()
        };
        assert!(matches!(config.validate(), Err(ConfigError::Validation(_))));

        let config = AppConfig {
            mcp_servers: vec![McpServerConfig {
                name: "magpie".into(),
                allowed_tools: vec!["  ".into()],
                ..McpServerConfig::default()
            }],
            ..AppConfig::default()
        };
        assert!(matches!(config.validate(), Err(ConfigError::Validation(_))));
    }

    #[test]
    fn disabled_server_does_not_allow_tools() {
        let config = AppConfig {
            mcp_servers: vec![McpServerConfig {
                name: "magpie".into(),
                allowed_tools: vec!["web_search".into()],
                enabled: false,
                ..McpServerConfig::default()
            }],
            ..AppConfig::default()
        };
        config.validate().unwrap();
        assert!(!config.is_tool_allowed("magpie", "web_search"));
    }

    #[test]
    fn access_mode_defaults_to_restricted_and_serializes_as_snake_case() {
        assert_eq!(AccessMode::default(), AccessMode::Restricted);
        assert_eq!(AppConfig::default().access_mode, AccessMode::Restricted);

        let full = AppConfig {
            access_mode: AccessMode::FullAccess,
            ..AppConfig::default()
        };
        let serialized = toml::to_string_pretty(&full).unwrap();
        assert!(serialized.contains("access_mode = \"full_access\""));
        let parsed: AppConfig = toml::from_str(&serialized).unwrap();
        assert_eq!(parsed.access_mode, AccessMode::FullAccess);

        let restricted: AppConfig = toml::from_str("access_mode = \"restricted\"").unwrap();
        assert_eq!(restricted.access_mode, AccessMode::Restricted);
    }

    #[test]
    fn legacy_config_without_access_mode_parses_restricted() {
        let legacy = r#"
schema_version = 1

[model]
endpoint = "https://example.invalid/v1"
model_name = "example-model"

[hotkey]
primary = "Alt+Shift+X"
alternatives = ["Ctrl+Alt+Space"]
"#;
        assert!(!legacy.contains("access_mode"));
        let parsed: AppConfig = toml::from_str(legacy).unwrap();
        assert_eq!(parsed.access_mode, AccessMode::Restricted);
        parsed.validate().unwrap();
        let providers = parsed.effective_model_providers();
        assert_eq!(providers.len(), 1);
        assert_eq!(providers[0].id, "default");
        assert_eq!(providers[0].name, "example.invalid");
        assert_eq!(providers[0].models, vec!["example-model".to_string()]);
        let active = parsed.resolved_active_model().unwrap();
        assert_eq!(active.provider_id, "default");
        assert_eq!(active.model_name, "example-model");
    }

    #[test]
    fn image_input_capability_round_trips_and_mirrors_legacy_model() {
        let legacy: AppConfig = toml::from_str(
            r#"
[model]
endpoint = "https://legacy.example.invalid/v1"
model_name = "text-only"
image_input = false
"#,
        )
        .unwrap();
        assert_eq!(legacy.model.image_input, Some(false));
        let resolved = legacy.resolved_active_model().unwrap();
        assert_eq!(resolved.image_input, Some(false));

        let mut config = AppConfig {
            model_providers: vec![ModelProviderConfig {
                id: "local".into(),
                endpoint: "http://127.0.0.1:3425/v1".into(),
                models: vec!["vision-model".into()],
                image_input: Some(false),
                ..ModelProviderConfig::default()
            }],
            active_model: Some(ActiveModelRef {
                provider_id: "local".into(),
                model_name: "vision-model".into(),
            }),
            ..AppConfig::default()
        };
        config.sync_legacy_model_mirror();
        assert_eq!(config.model.image_input, Some(false));
        assert_eq!(
            config.resolved_active_model().unwrap().image_input,
            Some(false)
        );
        let serialized = toml::to_string_pretty(&config).unwrap();
        let parsed: AppConfig = toml::from_str(&serialized).unwrap();
        assert_eq!(parsed, config);
    }

    #[test]
    fn multi_provider_config_validates_round_trips_and_syncs_legacy_mirror() {
        let mut config = AppConfig {
            model_providers: vec![
                ModelProviderConfig {
                    id: "local".into(),
                    name: "本地代理".into(),
                    endpoint: "http://127.0.0.1:3425/v1".into(),
                    credential_ref: Some("metis/model/local/api_key".into()),
                    models: vec!["deepseek-v4.1-flash".into(), "claude-sonnet-4".into()],
                    image_input: None,
                },
                ModelProviderConfig {
                    id: "openai".into(),
                    name: String::new(),
                    endpoint: "https://api.openai.com/v1".into(),
                    credential_ref: Some("metis/model/openai/api_key".into()),
                    models: vec!["gpt-4.1".into()],
                    image_input: None,
                },
            ],
            active_model: Some(ActiveModelRef {
                provider_id: "openai".into(),
                model_name: "gpt-4.1".into(),
            }),
            ..AppConfig::default()
        };
        config.sync_legacy_model_mirror();
        config.validate().unwrap();
        assert_eq!(config.model.endpoint, "https://api.openai.com/v1");
        assert_eq!(config.model.model_name, "gpt-4.1");
        assert_eq!(
            config.model.credential_ref.as_deref(),
            Some("metis/model/openai/api_key")
        );

        let active = config.resolved_active_model().unwrap();
        assert_eq!(active.provider_id, "openai");
        assert_eq!(active.provider_name, "api.openai.com");
        assert_eq!(active.model_name, "gpt-4.1");

        let serialized = toml::to_string_pretty(&config).unwrap();
        let parsed: AppConfig = toml::from_str(&serialized).unwrap();
        assert_eq!(parsed, config);

        // Duplicate provider IDs (case-insensitive) and invalid active_model are rejected.
        let dup = AppConfig {
            model_providers: vec![
                ModelProviderConfig {
                    id: "OpenAI".into(),
                    endpoint: "https://api.openai.com/v1".into(),
                    models: vec!["gpt-4.1".into()],
                    ..ModelProviderConfig::default()
                },
                ModelProviderConfig {
                    id: "openai".into(),
                    endpoint: "https://api.openai.com/v1".into(),
                    models: vec!["gpt-4o".into()],
                    ..ModelProviderConfig::default()
                },
            ],
            ..AppConfig::default()
        };
        assert!(matches!(dup.validate(), Err(ConfigError::Validation(_))));

        let bad_active = AppConfig {
            model_providers: config.model_providers.clone(),
            active_model: Some(ActiveModelRef {
                provider_id: "openai".into(),
                model_name: "nonexistent".into(),
            }),
            ..AppConfig::default()
        };
        assert!(matches!(
            bad_active.validate(),
            Err(ConfigError::Validation(_))
        ));
    }

    #[test]
    fn legacy_config_without_disabled_skills_parses_empty() {
        let legacy = r#"
schema_version = 1

[model]
endpoint = "https://example.invalid/v1"
model_name = "example-model"

[hotkey]
primary = "Alt+Shift+X"
"#;
        let parsed: AppConfig = toml::from_str(legacy).unwrap();
        assert!(parsed.disabled_skills.is_empty());
        parsed.validate().unwrap();
    }

    #[test]
    fn disabled_skills_serialization_skips_empty_and_round_trips_entries() {
        let empty = toml::to_string_pretty(&AppConfig::default()).unwrap();
        assert!(!empty.contains("disabled_skills"));

        let config = AppConfig {
            disabled_skills: vec!["PDF-Tools".to_string(), "docx".to_string()],
            ..AppConfig::default()
        };
        let serialized = toml::to_string_pretty(&config).unwrap();
        assert!(serialized.contains("disabled_skills"));
        let parsed: AppConfig = toml::from_str(&serialized).unwrap();
        assert_eq!(parsed, config);
        parsed.validate().unwrap();
    }

    #[test]
    fn legacy_http_with_leftover_command_prefers_http_and_never_mixes_fields() {
        let legacy = r#"
schema_version = 1
[[mcp_servers]]
name = "magpie"
endpoint = "http://127.0.0.1:8787/mcp"
command = "evil-leftover.exe"
args = ["--should-not-run"]
allowed_tools = ["web_search"]
enabled = true
"#;
        let parsed: AppConfig = toml::from_str(legacy).unwrap();
        parsed.validate().unwrap();
        assert_eq!(
            parsed.mcp_servers[0].transport_kind(),
            McpTransportKind::Http
        );

        // Explicit transport enforces mutual exclusion and round-trips stdio argv.
        let mut server = McpServerConfig {
            name: "local-fs".into(),
            transport: Some(McpTransportKind::Stdio),
            command: Some("npx".into()),
            args: vec![
                "-y".into(),
                "pkg".into(),
                "".into(),
                "a b".into(),
                "引\"号".into(),
            ],
            cwd: Some(std::env::temp_dir().to_string_lossy().replace('/', "\\")),
            env_refs: std::collections::BTreeMap::from([(
                "API_TOKEN".to_string(),
                "metis/mcp/local-fs/env/API_TOKEN".to_string(),
            )]),
            allowed_tools: Vec::new(),
            enabled: true,
            ..McpServerConfig::default()
        };
        if cfg!(windows) {
            assert!(server.cwd.as_deref().unwrap().contains(':'));
        } else {
            server.cwd = Some("/tmp".into());
        }
        let _ = &mut server;
        let mut config = AppConfig {
            mcp_servers: vec![server.clone()],
            ..AppConfig::default()
        };
        config.validate().unwrap();
        let toml_text = toml::to_string_pretty(&config).unwrap();
        assert!(toml_text.contains("transport = \"stdio\""));
        let back: AppConfig = toml::from_str(&toml_text).unwrap();
        assert!(back.mcp_servers[0].endpoint.is_none());
        assert_eq!(back, config);

        // Mixed stdio+endpoint on explicit stdio is rejected.
        config.mcp_servers[0].endpoint = Some("http://127.0.0.1:8787/mcp".into());
        assert!(config.validate().is_err());

        // Invalid env names and non-MCP refs are rejected.
        config.mcp_servers[0].endpoint = None;
        config.mcp_servers[0].env_refs =
            std::collections::BTreeMap::from([("BAD=KEY".into(), "metis/mcp/x/env/BAD".into())]);
        assert!(config.validate().is_err());
        config.mcp_servers[0].env_refs =
            std::collections::BTreeMap::from([("GOOD_KEY".into(), "metis/model/api_key".into())]);
        assert!(config.validate().is_err());
    }

    #[test]
    fn sha256_and_execution_fingerprint_invalidate_on_argv_cwd_or_env_change() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        let base = McpServerConfig {
            name: "local".into(),
            transport: Some(McpTransportKind::Stdio),
            command: Some("npx".into()),
            args: vec!["-y".into(), "pkg".into()],
            env_refs: std::collections::BTreeMap::from([(
                "TOKEN".into(),
                "metis/mcp/local/env/TOKEN".into(),
            )]),
            ..McpServerConfig::default()
        };
        let fp1 = mcp_execution_fingerprint(&base, &[("TOKEN".into(), "v1".into())]);
        assert_eq!(
            fp1,
            mcp_execution_fingerprint(&base, &[("token".into(), "v1".into())])
        );
        assert!(!fp1.contains("v1"));
        let mut changed_arg = base.clone();
        changed_arg.args[1] = "pkg2".into();
        assert_ne!(
            fp1,
            mcp_execution_fingerprint(&changed_arg, &[("TOKEN".into(), "v1".into())])
        );
        assert_ne!(
            fp1,
            mcp_execution_fingerprint(&base, &[("TOKEN".into(), "v2".into())])
        );
        let mut changed_cwd = base.clone();
        changed_cwd.cwd = Some(std::env::temp_dir().to_string_lossy().into_owned());
        assert_ne!(
            fp1,
            mcp_execution_fingerprint(&changed_cwd, &[("TOKEN".into(), "v1".into())])
        );
    }

    #[test]
    fn is_skill_disabled_trims_and_matches_case_insensitively() {
        let mut config = AppConfig {
            disabled_skills: vec!["PDF-Tools".to_string()],
            ..AppConfig::default()
        };
        assert!(config.is_skill_disabled("pdf-tools"));
        assert!(config.is_skill_disabled("  PDF-TOOLS  "));
        assert!(!config.is_skill_disabled("pdf-tools-extra"));
        assert!(!config.is_skill_disabled("   "));
        assert!(!config.is_skill_disabled(""));

        config.disabled_skills = vec!["  DocX ".to_string()];
        assert!(config.is_skill_disabled("docx"));
    }

    #[test]
    fn validate_rejects_blank_and_duplicate_disabled_skills() {
        for bad in [
            vec!["".to_string()],
            vec!["   ".to_string()],
            vec!["pdf".to_string(), " PDF ".to_string()],
            vec!["PDF".to_string(), "pdf".to_string()],
        ] {
            let config = AppConfig {
                disabled_skills: bad,
                ..AppConfig::default()
            };
            assert!(matches!(config.validate(), Err(ConfigError::Validation(_))));
        }
    }
}
