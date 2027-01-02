//! Persistent desktop backend runtime.
//!
//! Owns the SQLite store, `config.toml`, the Windows credential store, the
//! core `SessionCoordinator`, on-demand `AgentAdapter`s, the background MCP
//! service and standalone translation tasks. Everything here is independent of
//! GPUI so the full Phase 2 flow can be exercised end-to-end in tests with
//! loopback mock servers.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock, Weak};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::{DateTime, Local, Utc};
use metis_agent::adapter::{
    AdapterConfig, AdapterError, AgentAdapter, ApprovalHandler, ApprovalRequest, RunOutcome,
    RunRequest,
};
use metis_agent::builtin_tools::builtin_tool_registrations_with_secrets;
use metis_agent::connection::{
    ConnectionTestResult, FetchModelsResult, fetch_provider_models, test_model_connection,
};
use metis_agent::mcp::{McpServerConfig as AgentMcpServerConfig, McpService, McpStatus};
use metis_agent::policy::{MetisToolPolicy, ReadOnlyToolPolicy, ToolPolicy};
use metis_agent::provider::ProviderConfig;
use metis_core::config::validate_mcp_server_name as core_validate_mcp_server_name;
use metis_core::{
    AccessMode, ActiveModelRef, AppConfig, AppEvent, AppEventKind, AppPaths,
    CURRENT_MESSAGE_FORMAT_VERSION, ChatMessage, ClearSummary, ConfigStore, ImageAttachment,
    ImageReference, MAX_IMAGE_ATTACHMENT_BYTES, MAX_IMAGE_ATTACHMENTS, MCP_TRUST_STORE_KEY,
    McpServerConfig, McpTransportKind, MemoryActor, MemoryError, MemoryStore, MessageRole,
    ModelProviderConfig, QueueState, QueuedMessage, RecoveryReport, ResolvedModel, RunState,
    RunStatus, SessionCoordinator, SessionInfo, SessionSearchHit, SkillCatalog, SkillEntry,
    SkillSource, SourceLink, Store, ToolCallRecord, ToolPhase, TranslationContext, WorkspaceRoot,
    default_provider_display_name, mcp_execution_fingerprint, validate_env_var_name,
};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tokio::sync::{Notify, oneshot};
use uuid::Uuid;

use crate::credentials::{
    CredentialStore, MAX_SECRET_BYTES, MODEL_CREDENTIAL_REF, mcp_credential_ref,
    mcp_env_credential_ref, model_provider_credential_ref,
};
use crate::state::{
    MODEL_LABEL_MAX_CHARS, MemoryFactItem, MemoryHistoryItem, MemorySkillsSnapshot, ModelMenuItem,
    SkillMenuItem, SkillSourceKind, format_skill_invocation_prompt, model_short_name,
    parse_skill_invocation,
};

pub const DEFAULT_MCP_SERVER_NAME: &str = "magpie";
pub const DEFAULT_MCP_ALLOWED_TOOLS: [&str; 2] = ["web_search", "web_fetch"];
pub const DEFAULT_SESSION_TITLE: &str = "新会话";

/// Seed content written when the user opens SOUL.md before it exists.
const SOUL_TEMPLATE: &str = "# Soul\n\n## How I work\n\n## Never\n";

/// Build the chat system prompt with the base desktop instructions plus the
/// progressive-disclosure memory and skill sections read from disk.
///
/// Each dispatch reads fresh memory and supplies the same fresh catalog
/// used to expand the user's slash command.
fn build_chat_system_prompt(
    paths: &AppPaths,
    catalog: &SkillCatalog,
    access_mode: AccessMode,
    mcp_search_connected: bool,
    active_model: Option<&ResolvedModel>,
) -> String {
    let runtime_line = match active_model {
        Some(model) => format!(
            "当前运行：Metis v{}，当前模型：{}（服务商：{}）。",
            env!("CARGO_PKG_VERSION"),
            model.model_name,
            model.provider_name
        ),
        None => format!("当前运行：Metis v{}。", env!("CARGO_PKG_VERSION")),
    };
    let workspace = paths.workspace_dir.display();
    let env_line = if cfg!(windows) {
        format!("环境：Windows，Shell 为 PowerShell，工作区：{workspace}。")
    } else if cfg!(target_os = "macos") {
        format!("环境：macOS，Shell 为 bash/sh，工作区：{workspace}。")
    } else {
        format!("环境：Unix，Shell 为 bash/sh，工作区：{workspace}。")
    };
    let access_line = if access_mode.is_full_access() {
        "当前访问模式：完全访问（FullAccess）——本机文件与命令操作默认放行；~/.metis/config.toml 仅允许只读禁止修改，%LOCALAPPDATA%\\metis\\ 及毁灭性命令仍受硬保护。".to_string()
    } else {
        format!(
            "当前访问模式：限制访问（Restricted）——工作区 {workspace} 读写、常规只读查询（含只读 ~/.metis/config.toml）、记忆写入与技能读取默认放行；越界写入、修改 SOUL.md 或技能文件、系统变更命令会暂停等待用户审批；禁止修改 ~/.metis/config.toml 或访问 %LOCALAPPDATA%\\metis\\。"
        )
    };
    let search_hint = if mcp_search_connected {
        "MCP 联网搜索工具已连接，联网查询优先使用 MCP 工具，也可按需通过 builtin__shell 访问网络。"
    } else if cfg!(windows) {
        "未连接专用 MCP 联网搜索工具，但仍可通过 builtin__shell（如 curl.exe / Invoke-WebRequest）或已安装的联网技能访问网络（限制访问模式下发起网络命令会先请求用户确认）。"
    } else {
        "未连接专用 MCP 联网搜索工具，但仍可通过 builtin__shell（如 curl）或已安装的联网技能访问网络（限制访问模式下发起网络命令会先请求用户确认）。"
    };
    let mut prompt = format!(
        "你是 Metis（墨提斯），独立运行在本机的原生桌面端 Agent，拥有自己的主目录 ~/.metis/、工作区 {workspace}、长期记忆与技能体系；你不是 Orca、Claude Code、Codex 或其他任何工具的子会话或附庸。\n\
用用户的语言简洁回答；不要啰嗦、不要提前预告步骤。\n\
{runtime_line}\n\
{env_line}\n\
{access_line}\n\
4 个内置工具已就绪：builtin__read_file、builtin__write_file、builtin__edit_file、builtin__shell。\n\
查询本机配置或执行命令时，直接调用 builtin__shell，一次性给出清晰精简的命令并实际执行，不要编造；{search_hint}\n\
公共技能目录 ~/.agents/skills 中的技能仅作为按需借用的外部能力参考，不代表你运行在这些外部工具中；除非用户明确提及，不要主动探测外部工具的状态。\n\
不要声称执行了未执行的操作。"
    );
    if let Some(memory) = MemoryStore::new(paths.clone()).format_prompt_section() {
        prompt.push_str("\n\n");
        prompt.push_str(&memory);
    }
    if let Some(skills) = catalog.format_prompt_section(6000) {
        prompt.push_str("\n\n");
        prompt.push_str(&skills);
    }
    prompt
}

fn workspace_unavailable_message(root: &Path) -> String {
    format!(
        "工作区不可用：{}（文件夹不存在或无法访问）。请打开输入框下方的工作区菜单重新定位原工作区。",
        root.display()
    )
}

fn skill_name_is_disabled(disabled_skills: &[String], name: &str) -> bool {
    let needle = name.trim().to_lowercase();
    !needle.is_empty()
        && disabled_skills
            .iter()
            .any(|entry| entry.trim().to_lowercase() == needle)
}

fn skill_item_from_entry(skill: &SkillEntry, disabled_skills: &[String]) -> SkillMenuItem {
    let source = match &skill.source {
        SkillSource::MetisHome => SkillSourceKind::MetisHome,
        SkillSource::SharedAgents => SkillSourceKind::SharedAgents,
        SkillSource::Custom(_) => SkillSourceKind::Custom,
    };
    SkillMenuItem {
        name: skill.name.clone(),
        description: skill.description.clone(),
        source,
        skill_file: skill.skill_file.display().to_string(),
        skill_dir: skill.skill_dir.display().to_string(),
        enabled: !skill_name_is_disabled(disabled_skills, &skill.name),
        version: skill.version.clone(),
        allowed_tools: skill.allowed_tools.clone(),
        has_references: skill.has_references,
        has_templates: skill.has_templates,
        has_scripts: skill.has_scripts,
    }
}

/// Build the Settings "记忆与技能" view-model snapshot directly from disk.
pub fn build_memory_skills_snapshot(
    paths: &AppPaths,
    shared_skills_dir: Option<&Path>,
) -> MemorySkillsSnapshot {
    build_memory_skills_snapshot_with_disabled(paths, shared_skills_dir, &[])
}

/// Build the Settings "记忆与技能" view-model snapshot marking `disabled_skills` entries as disabled.
pub fn build_memory_skills_snapshot_with_disabled(
    paths: &AppPaths,
    shared_skills_dir: Option<&Path>,
    disabled_skills: &[String],
) -> MemorySkillsSnapshot {
    let catalog = SkillCatalog::discover_for_paths(paths, shared_skills_dir);
    memory_skills_view(paths, shared_skills_dir, &catalog, disabled_skills)
}

fn memory_skills_view(
    paths: &AppPaths,
    shared_skills_dir: Option<&Path>,
    catalog: &SkillCatalog,
    disabled_skills: &[String],
) -> MemorySkillsSnapshot {
    let skills = catalog
        .visible_skills()
        .into_iter()
        .map(|skill| skill_item_from_entry(skill, disabled_skills))
        .collect();
    let store = MemoryStore::new(paths.clone());
    let memory_facts = store
        .list_facts()
        .into_iter()
        .map(|fact| MemoryFactItem {
            raw_line: fact.raw_line,
            date: fact.date,
            text: fact.text,
        })
        .collect();
    let topic_files = store.list_topics();
    let journal_files = store.list_journals();
    let soul_content = store.read_soul();
    let has_soul = soul_content.is_some();
    let soul_line_count = soul_content
        .as_deref()
        .map(|s| s.lines().count())
        .unwrap_or(0);
    let history = store
        .history(10)
        .into_iter()
        .map(|entry| MemoryHistoryItem {
            id: entry.id,
            time_label: entry
                .at
                .with_timezone(&Local)
                .format("%Y-%m-%d %H:%M")
                .to_string(),
            actor_label: match entry.actor {
                MemoryActor::User => "用户",
                MemoryActor::Agent => "Agent",
                MemoryActor::Undo => "撤销",
            }
            .to_string(),
            added: entry.added,
            removed: entry.removed,
            undoable: entry.undoable,
        })
        .collect();
    MemorySkillsSnapshot {
        skills,
        metis_skills_dir: paths.skills_dir().display().to_string(),
        shared_skills_dir: shared_skills_dir.map(|dir| dir.display().to_string()),
        memory_facts,
        topic_files,
        has_soul,
        soul_path: paths.soul_path().display().to_string(),
        memory_path: paths.memory_index_path().display().to_string(),
        memory_dir: paths.memory_dir().display().to_string(),
        history,
        journal_files,
        memory_journal_dir: paths.memory_journal_dir().display().to_string(),
        soul_content,
        soul_line_count,
    }
}

type InputStamp = Option<(std::time::SystemTime, u64)>;

/// Only the UI may reuse a previous discovery. Check input stamps on reuse.
/// Limit the lifetime even if a filesystem preserves timestamps, a duplicate
/// skill becomes visible, or a previously empty skill directory gains a file.
struct CachedMemorySkills {
    built: Instant,
    inputs: Vec<(PathBuf, InputStamp)>,
    disabled_skills: Vec<String>,
    catalog: SkillCatalog,
    view: MemorySkillsSnapshot,
}

impl CachedMemorySkills {
    fn stamp(path: &Path) -> InputStamp {
        let meta = std::fs::metadata(path).ok()?;
        Some((meta.modified().ok()?, meta.len()))
    }

    fn current(&self, disabled_skills: &[String]) -> bool {
        self.built.elapsed() < Duration::from_secs(2)
            && self.disabled_skills == disabled_skills
            && self
                .inputs
                .iter()
                .all(|(path, stamp)| Self::stamp(path) == *stamp)
    }
}

fn memory_error_text(error: MemoryError) -> String {
    match error {
        MemoryError::SecretDetected { reason } => {
            format!("检测到疑似敏感信息，已拒绝写入记忆：{reason}")
        }
        MemoryError::FactNotFound { query } => format!("未找到匹配的记忆：{query}"),
        MemoryError::AmbiguousFact { query, matches } => {
            format!("“{query}” 匹配到 {matches} 条记忆，请指定更完整的文本")
        }
        MemoryError::NothingToUndo => "没有可撤销的记忆修改".to_string(),
        MemoryError::EmptyFact => "记忆内容不能为空".to_string(),
        other @ (MemoryError::AccidentalWipe { .. } | MemoryError::Io { .. }) => other.to_string(),
    }
}

fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path
    }
}

fn normalize_lexical_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

#[cfg(windows)]
fn platform_component_key(component: std::path::Component<'_>) -> String {
    use std::path::Component;
    match component {
        Component::Prefix(prefix) => {
            format!("0:{}", prefix.as_os_str().to_string_lossy().to_lowercase())
        }
        Component::RootDir => "1:".to_string(),
        Component::CurDir => "2:.".to_string(),
        Component::ParentDir => "3:..".to_string(),
        Component::Normal(name) => format!("4:{}", name.to_string_lossy().to_lowercase()),
    }
}

/// Compare paths for equality using platform filesystem semantics (`Path::eq`
/// stays case-sensitive on Windows, where NTFS paths are not).
fn path_eq_platform(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    {
        a.components()
            .map(platform_component_key)
            .eq(b.components().map(platform_component_key))
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

/// Component-boundary `starts_with` with the same case rules as
/// [`path_eq_platform`].
fn path_starts_with_platform(path: &Path, root: &Path) -> bool {
    #[cfg(windows)]
    {
        let mut path_keys = path.components().map(platform_component_key);
        for root_key in root.components().map(platform_component_key) {
            if path_keys.next().as_deref() != Some(root_key.as_str()) {
                return false;
            }
        }
        true
    }
    #[cfg(not(windows))]
    {
        path.starts_with(root)
    }
}

/// Canonicalize an existing target (or its nearest existing ancestor plus the
/// remaining suffix) without `\\?\` prefixes so boundary comparisons resolve
/// symlinks and `..` segments consistently on Windows.
fn canonicalize_asset_path(path: &Path) -> PathBuf {
    let normalized = normalize_lexical_path(path);
    if let Ok(real) = std::fs::canonicalize(&normalized) {
        return strip_verbatim_prefix(real);
    }
    let mut suffix = Vec::new();
    let mut current = normalized.as_path();
    while let Some(parent) = current.parent() {
        if let Some(name) = current.file_name() {
            suffix.push(name.to_os_string());
        }
        if let Ok(real) = std::fs::canonicalize(parent) {
            let mut resolved = strip_verbatim_prefix(real);
            for part in suffix.iter().rev() {
                resolved.push(part);
            }
            return resolved;
        }
        if parent == current {
            break;
        }
        current = parent;
    }
    normalized
}

/// Prepare a known local memory/skill asset before handing it to the OS
/// shell: ensure directories and seed MEMORY.md / SOUL.md when missing.
///
/// Only `SOUL.md`, `MEMORY.md`, `memory/`, `skills/`, the shared skills root,
/// and discovered skill entries (including symlinked / junction-linked skill
/// directories) are allowed; config, runtime data, and symlink/`..` escapes
/// from memory or persona files are rejected.
fn prepare_local_asset_path(
    paths: &AppPaths,
    shared_skills_dir: Option<&Path>,
    raw_path: &str,
) -> Result<PathBuf, String> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return Err("路径为空".to_string());
    }
    let target = PathBuf::from(trimmed);
    let resolved = canonicalize_asset_path(&target);
    let lexical = normalize_lexical_path(&target);

    let canon_data = canonicalize_asset_path(&paths.data_dir);
    let canon_config = canonicalize_asset_path(&paths.config_path());
    let lexical_data = normalize_lexical_path(&paths.data_dir);
    let lexical_config = normalize_lexical_path(&paths.config_path());
    let is_hard_denied = |candidate: &Path| {
        path_starts_with_platform(candidate, &canon_data)
            || path_starts_with_platform(candidate, &lexical_data)
            || path_eq_platform(candidate, &canon_config)
            || path_eq_platform(candidate, &lexical_config)
    };
    if is_hard_denied(&resolved) || is_hard_denied(&lexical) {
        return Err(format!(
            "禁止打开配置文件或运行数据目录：{}",
            target.display()
        ));
    }

    let canon_soul = canonicalize_asset_path(&paths.soul_path());
    let canon_memory_index = canonicalize_asset_path(&paths.memory_index_path());
    let canon_memory = canonicalize_asset_path(&paths.memory_dir());
    let canon_journal = canonicalize_asset_path(&paths.memory_journal_dir());
    let canon_skills = canonicalize_asset_path(&paths.skills_dir());
    let canon_shared = shared_skills_dir.map(canonicalize_asset_path);

    let is_soul = path_eq_platform(&resolved, &canon_soul);
    let is_memory_index = path_eq_platform(&resolved, &canon_memory_index);
    let allowed_dirs = [
        Some(canon_memory.as_path()),
        Some(canon_journal.as_path()),
        Some(canon_skills.as_path()),
        canon_shared.as_deref(),
    ];
    let in_allowed_dir = allowed_dirs
        .into_iter()
        .flatten()
        .any(|root| path_starts_with_platform(&resolved, root));

    // `SkillCatalog::discover` follows symlinks and Windows directory junctions
    // under skill roots (e.g. `npx skills` / Magpie store links). Allow opening
    // the exact lexical `skill_dir` / `skill_file` of a discovered entry even
    // when `resolved` lives outside the skill roots, provided it is not
    // protected data/config (already checked on both forms above) and does not
    // resolve to `home_dir` or an ancestor of protected paths.
    let is_discovered_skill_asset = if is_soul || is_memory_index || in_allowed_dir {
        false
    } else {
        let canon_home = canonicalize_asset_path(&paths.home_dir);
        let resolves_to_broad_root = |dir: &Path| {
            path_eq_platform(dir, &canon_home)
                || path_starts_with_platform(&canon_data, dir)
                || path_starts_with_platform(&canon_config, dir)
        };
        if resolves_to_broad_root(&resolved) || resolves_to_broad_root(&lexical) {
            false
        } else {
            let catalog = SkillCatalog::discover_for_paths(paths, shared_skills_dir);
            catalog.skills.iter().any(|skill| {
                let skill_dir = normalize_lexical_path(&skill.skill_dir);
                let skill_file = normalize_lexical_path(&skill.skill_file);
                path_eq_platform(&lexical, &skill_dir) || path_eq_platform(&lexical, &skill_file)
            })
        }
    };

    if !is_soul && !is_memory_index && !in_allowed_dir && !is_discovered_skill_asset {
        return Err(format!(
            "路径不在允许打开的记忆或技能范围内：{}",
            target.display()
        ));
    }

    let store = MemoryStore::new(paths.clone());
    if path_eq_platform(&resolved, &canon_skills)
        || path_eq_platform(&resolved, &canon_memory)
        || path_eq_platform(&resolved, &canon_journal)
        || canon_shared
            .as_deref()
            .is_some_and(|dir| path_eq_platform(dir, &resolved))
    {
        std::fs::create_dir_all(&target)
            .map_err(|error| format!("创建目录失败 {}：{error}", target.display()))?;
    } else if is_memory_index {
        store
            .ensure_layout()
            .map_err(|error| format!("初始化记忆文件失败：{error}"))?;
    } else if is_soul {
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("创建目录失败 {}：{error}", parent.display()))?;
        }
        if !target.exists() {
            std::fs::write(&target, SOUL_TEMPLATE)
                .map_err(|error| format!("创建 SOUL.md 失败：{error}"))?;
        }
    }
    Ok(target)
}

fn open_local_path_with_system(target: &Path) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        crate::platform::windows::window::open_local_path(target)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let opener = if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        };
        std::process::Command::new(opener)
            .arg(target)
            .spawn()
            .map(|_| ())
            .map_err(|error| format!("无法打开路径 {}：{error}", target.display()))
    }
}

const TRANSLATION_SYSTEM_PROMPT: &str = "你是一个独立的翻译引擎。将用户消息翻译为中文；如果原文主要是中文，则翻译为英文。\n\
只输出译文本身，不要解释、不要加引号、不要输出原文。保持原文的语气、格式、数字和专有名词。";

const RUN_TIMEOUT: Duration = Duration::from_secs(120);
const MODEL_PROVIDER_TIMEOUT: Duration = Duration::from_secs(90);
const MCP_CONNECT_TIMEOUT: Duration = Duration::from_secs(12);
/// Coalesce streaming assistant text and run progress into periodic SQLite
/// writes. Non-text state transitions are still persisted immediately.
const STREAM_FLUSH_INTERVAL: Duration = Duration::from_millis(90);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

// ---------------------------------------------------------------------------
// Public views and events
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpStateView {
    NotConfigured,
    Disconnected,
    Connecting,
    Connected {
        tool_count: usize,
        allowed_tools: Vec<String>,
        advertised_count: usize,
        missing_whitelist: Vec<String>,
    },
    Degraded {
        reason: String,
        allowed_tools: Vec<String>,
        missing_whitelist: Vec<String>,
    },
    /// Local stdio command is configured/enabled but its execution fingerprint
    /// has not been explicitly confirmed by the user (or changed afterwards).
    AwaitingTrust,
}

impl McpStateView {
    pub fn is_connected(&self) -> bool {
        matches!(self, McpStateView::Connected { .. })
    }

    pub fn label(&self) -> String {
        match self {
            McpStateView::NotConfigured => "未配置".to_string(),
            McpStateView::Disconnected => "未连接".to_string(),
            McpStateView::Connecting => "连接中…".to_string(),
            McpStateView::Connected { tool_count, .. } => format!("已连接 · {tool_count} 个工具"),
            McpStateView::Degraded { reason, .. } => format!("降级：{reason}"),
            McpStateView::AwaitingTrust => "待确认运行".to_string(),
        }
    }

    pub fn available_tools(&self) -> Vec<String> {
        match self {
            McpStateView::Connected { allowed_tools, .. }
            | McpStateView::Degraded { allowed_tools, .. } => allowed_tools.clone(),
            _ => Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelProviderView {
    pub id: String,
    pub name: String,
    pub endpoint: String,
    pub credential_ref: Option<String>,
    pub has_api_key: bool,
    pub models: Vec<String>,
}

/// Flattened selectable model entry used by `/model` and the composer switcher.
pub type SelectableModel = ModelMenuItem;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelView {
    pub configured: bool,
    pub active_provider_id: Option<String>,
    pub active_provider_name: String,
    pub base_url: String,
    pub model_name: String,
    pub credential_ref: Option<String>,
    pub has_api_key: bool,
    pub providers: Vec<ModelProviderView>,
    pub selectable: Vec<SelectableModel>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpEnvView {
    pub key: String,
    pub has_value: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpView {
    pub configured: bool,
    pub enabled: bool,
    pub server_name: String,
    pub transport: McpTransportKind,
    pub endpoint: String,
    pub has_token: bool,
    pub command: String,
    pub args: Vec<String>,
    pub cwd: String,
    /// Environment variable names and whether a secret value exists; values
    /// themselves never enter `McpView` (so snapshots/screenshots cannot leak).
    pub env: Vec<McpEnvView>,
    pub allowed_tools: Vec<String>,
    /// For stdio: current execution fingerprint matches stored confirmation.
    /// Always `true` for HTTP (no local command trust gate).
    pub trusted: bool,
    pub status: McpStateView,
}

impl Default for McpView {
    fn default() -> Self {
        default_mcp_view()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotkeyView {
    pub primary: String,
    pub alternatives: Vec<String>,
}

/// Resolved workspace root for the active session. `available` is computed
/// from the filesystem on background lanes; the UI only reads this snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceView {
    pub root: PathBuf,
    pub is_default: bool,
    pub available: bool,
}

/// Result of changing a session's workspace root (in place before the first
/// message, by creating a new session once history exists, or repairing the
/// original session in place through explicit relocation).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceChangeView {
    pub session_id: String,
    pub created_new: bool,
    pub relocated: bool,
    pub workspace: WorkspaceView,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSummary {
    pub id: String,
    pub title: String,
    pub summary: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub status: Option<RunStatus>,
    pub queue_len: usize,
    pub has_draft: bool,
}

/// A tool call currently waiting for the user's approval.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingApprovalView {
    pub tool_call_id: String,
    pub server_name: String,
    pub tool_name: String,
    pub summary: String,
}

impl PendingApprovalView {
    /// Model-facing external tool name, e.g. `builtin__shell`.
    pub fn display_name(&self) -> String {
        if self.server_name.is_empty() {
            self.tool_name.clone()
        } else {
            format!("{}__{}", self.server_name, self.tool_name)
        }
    }
}

/// Lightweight per-session context meter shown in the status bar.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ContextMeter {
    pub message_count: usize,
    pub estimated_chars: usize,
    pub estimated_tokens: usize,
    pub last_turn_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SessionView {
    pub id: String,
    pub title: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub scroll_anchor: Option<String>,
    pub draft: String,
    pub draft_attachments: Vec<ImageAttachment>,
    pub draft_next_number: u32,
    pub messages: Vec<ChatMessage>,
    pub queue: Vec<QueuedMessage>,
    pub queue_paused: bool,
    pub active_run: Option<RunState>,
    pub latest_run: Option<RunState>,
    pub runs: Vec<RunState>,
    pub tool_calls: Vec<ToolCallRecord>,
    pub failure_step: Option<String>,
    pub failure_reason: Option<String>,
    pub retryable: bool,
    pub pending_approval: Option<PendingApprovalView>,
    pub meter: ContextMeter,
    pub workspace: WorkspaceView,
}

#[derive(Debug, Clone, PartialEq)]
pub struct StateSnapshot {
    pub active_session_id: Option<String>,
    pub sessions: Vec<SessionSummary>,
    pub current: Option<SessionView>,
    pub model: ModelView,
    /// Legacy single-server view (first configured server) kept for existing
    /// callers; multi-server consumers read `mcp_servers`.
    pub mcp: McpView,
    /// One view per configured MCP server, in configuration order.
    pub mcp_servers: Vec<McpView>,
    pub hotkey: HotkeyView,
    pub access_mode: AccessMode,
    pub workspace: WorkspaceView,
    pub recovery: RecoveryReport,
    pub memory_skills: MemorySkillsSnapshot,
}

impl StateSnapshot {
    /// Blank snapshot used when the backend failed to start or before the
    /// first real snapshot arrives.
    pub fn empty() -> Self {
        Self {
            active_session_id: None,
            sessions: Vec::new(),
            current: None,
            model: ModelView {
                configured: false,
                active_provider_id: None,
                active_provider_name: String::new(),
                base_url: String::new(),
                model_name: String::new(),
                credential_ref: None,
                has_api_key: false,
                providers: Vec::new(),
                selectable: Vec::new(),
            },
            mcp: default_mcp_view(),
            mcp_servers: Vec::new(),
            hotkey: HotkeyView {
                primary: crate::platform::windows::hotkey::DEFAULT_HOTKEY.to_string(),
                alternatives: Vec::new(),
            },
            access_mode: AccessMode::Restricted,
            workspace: WorkspaceView {
                root: PathBuf::new(),
                is_default: true,
                available: false,
            },
            recovery: RecoveryReport::default(),
            memory_skills: MemorySkillsSnapshot::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoticeLevel {
    Info,
    Warning,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoticeAction {
    OpenModelSettings,
    OpenMcpSettings,
    RetryLast,
    ContinueQueue,
    ChooseWorkspace,
    ReplaceReference(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub level: NoticeLevel,
    pub message: String,
    pub action: Option<NoticeAction>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranslationEvent {
    Started {
        id: u64,
    },
    Delta {
        id: u64,
        delta: String,
    },
    Finished {
        id: u64,
        ok: bool,
        cancelled: bool,
        message: Option<String>,
        translated: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpTestReport {
    pub request_id: u64,
    pub ok: bool,
    pub server_name: String,
    pub elapsed_ms: u64,
    pub state: McpStateView,
    pub message: String,
    /// Full discovered tool directory (raw name, description) from the last
    /// successful `tools/list`. Settings-only; never grants authorization.
    pub catalog: Vec<(String, String)>,
}

#[derive(Debug, Clone)]
pub enum BackendEvent {
    Snapshot(Box<StateSnapshot>),
    App(AppEvent),
    Translation(TranslationEvent),
    ModelTest(ConnectionTestResult),
    ModelsFetched {
        provider_id: Option<String>,
        result: FetchModelsResult,
    },
    McpTest(McpTestReport),
    Notice(Notice),
}

#[derive(Debug, Clone)]
pub struct ModelSettingsInput {
    pub endpoint: String,
    pub model_name: String,
    /// Empty keeps the currently stored key.
    pub api_key: String,
    pub clear_api_key: bool,
}

#[derive(Debug, Clone)]
pub struct ModelProviderInput {
    /// Existing provider ID to update, or `None` to create a new provider.
    pub id: Option<String>,
    pub name: String,
    pub endpoint: String,
    /// Empty keeps the currently stored key for this provider.
    pub api_key: String,
    pub clear_api_key: bool,
    /// Ordered list of model IDs under this provider.
    pub models: Vec<String>,
    /// Optional model ID under this provider to activate right after saving.
    pub activate_model: Option<String>,
}

#[derive(Debug, Clone)]
pub struct FetchModelsInput {
    pub provider_id: Option<String>,
    pub endpoint: String,
    /// Optional unsaved API key typed in the form; empty falls back to the
    /// provider's stored credential if any.
    pub api_key: String,
    pub clear_api_key: bool,
}

#[derive(Debug, Clone)]
pub struct TestProviderModelInput {
    pub provider_id: Option<String>,
    pub endpoint: String,
    pub model_name: String,
    pub api_key: String,
    pub clear_api_key: bool,
}

#[derive(Clone, PartialEq, Eq)]
pub struct McpEnvInput {
    pub key: String,
    /// Plaintext secret value typed by the user (or parsed from JSON). Empty
    /// means "keep existing saved value" for an unchanged existing key.
    pub value: String,
}

impl std::fmt::Debug for McpEnvInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpEnvInput")
            .field("key", &self.key)
            .field("has_value", &!self.value.is_empty())
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct McpSettingsInput {
    pub enabled: bool,
    pub server_name: String,
    pub transport: McpTransportKind,
    pub endpoint: String,
    /// Empty keeps the currently stored token.
    pub bearer_token: String,
    pub clear_token: bool,
    pub command: String,
    /// Exact argv elements (untrimmed, empty strings preserved).
    pub args: Vec<String>,
    pub cwd: String,
    pub env: Vec<McpEnvInput>,
    /// Comma/whitespace separated tool whitelist.
    pub allowed_tools: String,
}

impl Default for McpSettingsInput {
    fn default() -> Self {
        Self {
            enabled: true,
            server_name: String::new(),
            transport: McpTransportKind::Http,
            endpoint: String::new(),
            bearer_token: String::new(),
            clear_token: false,
            command: String::new(),
            args: Vec::new(),
            cwd: String::new(),
            env: Vec::new(),
            allowed_tools: String::new(),
        }
    }
}

impl std::fmt::Debug for McpSettingsInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpSettingsInput")
            .field("enabled", &self.enabled)
            .field("server_name", &self.server_name)
            .field("transport", &self.transport)
            .field("endpoint", &self.endpoint)
            .field("has_bearer_token", &!self.bearer_token.is_empty())
            .field("clear_token", &self.clear_token)
            .field("command", &self.command)
            .field("arg_count", &self.args.len())
            .field("cwd", &self.cwd)
            .field("env", &self.env)
            .field("allowed_tools", &self.allowed_tools)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubmitOutcomeView {
    Started { session_id: String, run_id: String },
    Queued { session_id: String, item_id: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubmitError {
    Empty,
    ModelNotConfigured(String),
    /// The active model is known to reject image input; rejected before any
    /// request or session mutation so the caller keeps its draft.
    VisionUnsupported(String),
    /// The session workspace folder is missing or inaccessible; rejected
    /// without falling back to the default workspace.
    WorkspaceUnavailable(String),
    InvalidReference {
        id: String,
        message: String,
    },
    Internal(String),
}

impl std::fmt::Display for SubmitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SubmitError::InvalidReference { message, .. } => write!(f, "{message}"),
            SubmitError::Empty => write!(f, "消息内容不能为空"),
            SubmitError::ModelNotConfigured(message)
            | SubmitError::VisionUnsupported(message)
            | SubmitError::WorkspaceUnavailable(message)
            | SubmitError::Internal(message) => {
                write!(f, "{message}")
            }
        }
    }
}

impl std::error::Error for SubmitError {}

// ---------------------------------------------------------------------------
// Internal runtime state
// ---------------------------------------------------------------------------

/// Live connection state for one enabled MCP server. Each server owns an
/// independent `McpService` so status, failures, refresh and revocation stay
/// isolated from every other server.
struct McpServerRuntime {
    service: Arc<McpService>,
    view: McpStateView,
    /// Per-entry generation used to discard stale connect results.
    generation: u64,
    /// Fingerprint of the connection identity (name/endpoint/tools/token).
    signature: u64,
}

struct McpRuntime {
    /// Keyed by lower-cased server name.
    servers: BTreeMap<String, McpServerRuntime>,
}

struct ActiveRun {
    run_id: String,
    adapter: Arc<AgentAdapter>,
    buffer: Arc<Mutex<RunBuffer>>,
    cancel_flag: Arc<AtomicBool>,
    cancel_notify: Arc<Notify>,
}

#[derive(Debug, Default)]
struct RunBuffer {
    assistant_message_id: String,
    text: String,
    sources: Vec<SourceLink>,
    last_seq: u64,
    persisted_len: usize,
    persisted_sources: Vec<SourceLink>,
    /// Last run state successfully written to SQLite for this run.
    persisted_run: Option<RunState>,
}

struct ActiveTranslation {
    id: u64,
    adapter: Arc<AgentAdapter>,
    cancel_flag: Arc<AtomicBool>,
    cancel_notify: Arc<Notify>,
}

struct RunExecution {
    session_id: String,
    run_id: String,
    prompt: String,
    attachments: Vec<ImageAttachment>,
    history: Vec<ChatMessage>,
    adapter: Arc<AgentAdapter>,
    buffer: Arc<Mutex<RunBuffer>>,
    cancel_flag: Arc<AtomicBool>,
    cancel_notify: Arc<Notify>,
    vision_rejection_key: Option<String>,
}

struct PendingApproval {
    view: PendingApprovalView,
    decision: oneshot::Sender<bool>,
}

/// Bridges the agent's async approval gate to the desktop backend.
struct DesktopApprovalHandler {
    inner: Weak<BackendInner>,
    session_id: String,
}

impl DesktopApprovalHandler {
    fn new(inner: &Arc<BackendInner>, session_id: &str) -> Self {
        Self {
            inner: Arc::downgrade(inner),
            session_id: session_id.to_string(),
        }
    }
}

struct PendingApprovalGuard {
    inner: Arc<BackendInner>,
    key: (String, String),
}

impl Drop for PendingApprovalGuard {
    fn drop(&mut self) {
        let removed = lock(&self.inner.pending_approvals).remove(&self.key);
        if removed.is_some() {
            self.inner.emit_snapshot();
        }
    }
}

#[async_trait]
impl ApprovalHandler for DesktopApprovalHandler {
    async fn request_approval(&self, request: ApprovalRequest) -> bool {
        let Some(inner) = self.inner.upgrade() else {
            return false;
        };
        let session_id = if request.session_id.is_empty() {
            self.session_id.clone()
        } else {
            request.session_id.clone()
        };
        let key = (session_id, request.tool_call_id.clone());
        let view = PendingApprovalView {
            tool_call_id: request.tool_call_id.clone(),
            server_name: request.server_name.clone(),
            tool_name: request.tool_name.clone(),
            summary: request.summary.clone(),
        };
        let (decision_tx, decision_rx) = oneshot::channel();
        {
            let mut pending = lock(&inner.pending_approvals);
            pending.insert(
                key.clone(),
                PendingApproval {
                    view,
                    decision: decision_tx,
                },
            );
        }
        inner.emit_snapshot();
        let _guard = PendingApprovalGuard {
            inner: Arc::clone(&inner),
            key,
        };
        decision_rx.await.unwrap_or(false)
    }
}

struct RuntimeState {
    mcp: McpRuntime,
    active_runs: HashMap<String, Arc<ActiveRun>>,
    translation: Option<ActiveTranslation>,
    mcp_generation: u64,
}

/// Only durable data is reused. Snapshots own their copies so streaming,
/// approvals and other in-memory overlays can never mutate the cache.
#[derive(Default)]
struct SnapshotHistory {
    summaries: Option<Vec<SessionSummary>>,
    session_id: Option<String>,
    messages: Option<Vec<ChatMessage>>,
    runs: Option<Vec<RunState>>,
}

struct BackendInner {
    history: Mutex<SnapshotHistory>,
    paths: AppPaths,
    shared_skills_dir: Option<PathBuf>,
    memory_skills_cache: Mutex<Option<Arc<CachedMemorySkills>>>,
    store: Store,
    config_store: ConfigStore,
    credentials: Arc<dyn CredentialStore>,
    coordinator: SessionCoordinator,
    handle: tokio::runtime::Handle,
    event_tx: UnboundedSender<BackendEvent>,
    config: Mutex<AppConfig>,
    runtime: Mutex<RuntimeState>,
    /// Persisted stdio execution trust (`server_name_lower -> sha256 hex`).
    mcp_trust: Mutex<HashMap<String, String>>,
    recovery: Mutex<RecoveryReport>,
    translation_id: AtomicU64,
    startup_notice: Mutex<Option<Notice>>,
    pending_approvals: Mutex<HashMap<(String, String), PendingApproval>>,
    access_mode: Arc<RwLock<AccessMode>>,
    /// Serializes run finalization with regenerate truncation so a finishing
    /// run can never resurrect truncated rows or touch the replacement run.
    lifecycle_lock: Mutex<()>,
}

/// Cheap cloneable handle to the backend runtime.
#[derive(Clone)]
pub struct Backend {
    inner: Arc<BackendInner>,
}

impl Backend {
    /// Open the persistent store, load config, run crash recovery, register
    /// sessions/queues, and start background MCP connection if configured.
    ///
    /// Must be called from within a Tokio runtime context.
    pub fn open(
        paths: AppPaths,
        credentials: Arc<dyn CredentialStore>,
        event_tx: UnboundedSender<BackendEvent>,
    ) -> Result<Self, String> {
        let shared_skills_dir = AppPaths::resolve_shared_skills_dir();
        Self::open_with_shared_skills_dir(paths, shared_skills_dir, credentials, event_tx)
    }

    /// Open the backend with an explicit shared skills root (used by tests and
    /// by callers that override the default `~/.agents/skills` location).
    pub fn open_with_shared_skills_dir(
        paths: AppPaths,
        shared_skills_dir: Option<PathBuf>,
        credentials: Arc<dyn CredentialStore>,
        event_tx: UnboundedSender<BackendEvent>,
    ) -> Result<Self, String> {
        let handle = tokio::runtime::Handle::try_current()
            .map_err(|error| format!("需要 Tokio runtime 才能启动后端：{error}"))?;
        paths
            .ensure_directories()
            .map_err(|error| format!("创建 Metis 目录失败：{error}"))?;
        let _ = MemoryStore::new(paths.clone()).ensure_layout();
        let _ = metis_core::ensure_starter_skills(&paths);
        let store = Store::open(paths.database_path())
            .map_err(|error| format!("打开 SQLite 数据库失败：{error}"))?;
        let config_store = ConfigStore::from_paths(&paths);

        let mut startup_notice = None;
        let config = match config_store.load() {
            Ok(config) => config,
            Err(metis_core::ConfigError::NotFound(_)) => config_store
                .load_or_init()
                .map_err(|error| format!("初始化 config.toml 失败：{error}"))?,
            Err(error) => {
                // Never overwrite a corrupt config automatically; run with
                // defaults in memory and tell the user.
                startup_notice = Some(Notice {
                    level: NoticeLevel::Error,
                    message: format!(
                        "配置文件 ~/.metis/config.toml 无法加载：{error}。当前使用默认配置，修复后保存会覆盖它。"
                    ),
                    action: Some(NoticeAction::OpenModelSettings),
                });
                AppConfig::default()
            }
        };
        config
            .validate()
            .map_err(|error| format!("config.toml 校验失败：{error}"))?;

        let recovery = store
            .recover_after_crash()
            .map_err(|error| format!("启动崩溃恢复失败：{error}"))?;

        let coordinator = SessionCoordinator::new();
        let sessions = store
            .list_sessions()
            .map_err(|error| format!("加载会话列表失败：{error}"))?;
        let mut queues = store
            .load_queues()
            .map_err(|error| format!("加载队列失败：{error}"))?;
        for session in sessions {
            let saved = queues.remove_entry(&session.id);
            coordinator.register_session(session);
            if let Some((id, (mut state, items))) = saved {
                if !items.is_empty() && recovery.paused_sessions.binary_search(&id).is_ok() {
                    state = QueueState::Paused;
                }
                coordinator
                    .restore_queue(&id, state, items)
                    .map_err(|error| format!("恢复队列失败：{error}"))?;
            }
        }
        match store
            .get_active_session_id()
            .map_err(|error| format!("读取活跃会话失败：{error}"))?
        {
            Some(id) if coordinator.session(&id).is_some() => {
                coordinator
                    .set_active_session(Some(&id))
                    .map_err(|error| format!("恢复活跃会话失败：{error}"))?;
            }
            _ => {
                coordinator.set_active_session(None).ok();
            }
        }

        let access_mode = Arc::new(RwLock::new(config.access_mode));
        let initial_mcp_trust_map = load_mcp_trust_map(&store);
        let inner = Arc::new(BackendInner {
            history: Mutex::default(),
            memory_skills_cache: Mutex::new(None),
            paths,
            shared_skills_dir,
            store,
            config_store,
            credentials,
            coordinator,
            handle,
            event_tx,
            config: Mutex::new(config.clone()),
            runtime: Mutex::new(RuntimeState {
                mcp: McpRuntime {
                    servers: BTreeMap::new(),
                },
                active_runs: HashMap::new(),
                translation: None,
                mcp_generation: 0,
            }),
            mcp_trust: Mutex::new(initial_mcp_trust_map),
            recovery: Mutex::new(recovery),
            translation_id: AtomicU64::new(0),
            startup_notice: Mutex::new(startup_notice),
            pending_approvals: Mutex::new(HashMap::new()),
            access_mode,
            lifecycle_lock: Mutex::new(()),
        });
        let backend = Self { inner };
        backend.inner.reconcile_mcp_runtime(&config);
        Ok(backend)
    }

    pub fn paths(&self) -> &AppPaths {
        &self.inner.paths
    }

    pub fn config(&self) -> AppConfig {
        lock(&self.inner.config).clone()
    }

    /// Snapshot used by UI startup / restart tests.
    pub fn snapshot(&self) -> StateSnapshot {
        self.inner.snapshot()
    }

    /// In-memory active session id tracked by the coordinator (no store I/O).
    pub(crate) fn active_session_id(&self) -> Option<String> {
        self.inner.coordinator.active_session_id()
    }

    pub fn take_startup_notice(&self) -> Option<Notice> {
        lock(&self.inner.startup_notice).take()
    }

    // ---- memory & skills --------------------------------------------------

    /// Re-read `SOUL.md`, `MEMORY.md`, topics and skill directories from disk,
    /// broadcast a fresh snapshot, and return the rebuilt view-model.
    pub fn refresh_memory_skills(&self) -> MemorySkillsSnapshot {
        self.inner.invalidate_memory_skills();
        let snapshot = self.inner.snapshot();
        let view = snapshot.memory_skills.clone();
        self.inner.emit(BackendEvent::Snapshot(Box::new(snapshot)));
        view
    }

    /// Append one long-term memory fact to `MEMORY.md` as the user.
    pub fn add_memory_fact(&self, fact: &str) -> Result<String, String> {
        let entry = MemoryStore::new(self.inner.paths.clone())
            .add_fact(fact, MemoryActor::User)
            .map_err(memory_error_text)?;
        self.inner.invalidate_memory_skills();
        self.inner.emit_snapshot();
        let closed = if entry.removed.is_empty() {
            String::new()
        } else {
            format!("，替换 {} 条", entry.removed.len())
        };
        Ok(format!(
            "已写入 MEMORY.md：新增 {} 条{closed}",
            entry.added.len()
        ))
    }

    /// Remove one fact from `MEMORY.md` by exact line or unique substring.
    pub fn forget_memory_fact(&self, target: &str) -> Result<String, String> {
        let entry = MemoryStore::new(self.inner.paths.clone())
            .forget_fact(target, MemoryActor::User)
            .map_err(memory_error_text)?;
        self.inner.invalidate_memory_skills();
        self.inner.emit_snapshot();
        Ok(format!(
            "已从 MEMORY.md 移除 {} 条记忆",
            entry.removed.len()
        ))
    }

    /// Undo the newest undoable memory change and record the undo entry.
    pub fn undo_memory_change(&self) -> Result<String, String> {
        MemoryStore::new(self.inner.paths.clone())
            .undo_last_change()
            .map_err(memory_error_text)?;
        self.inner.invalidate_memory_skills();
        self.inner.emit_snapshot();
        Ok("已撤销最近一次记忆修改".to_string())
    }

    /// Enable or disable a discovered skill by name (case-insensitive), persisting
    /// the blacklist to `config.toml` and refreshing the cached snapshot.
    pub fn set_skill_enabled(&self, name: String, enabled: bool) -> Result<String, String> {
        let target = name.trim();
        if target.is_empty() {
            return Err("未指定技能名称".to_string());
        }
        let mut config = self.config();
        if enabled {
            let needle = target.to_lowercase();
            config
                .disabled_skills
                .retain(|entry| entry.trim().to_lowercase() != needle);
        } else if !config.is_skill_disabled(target) {
            config.disabled_skills.push(target.to_string());
        }
        config
            .validate()
            .map_err(|error| format!("配置校验失败：{error}"))?;
        self.inner
            .config_store
            .save(&config)
            .map_err(|error| format!("保存 config.toml 失败：{error}"))?;
        *lock(&self.inner.config) = config;
        self.inner.invalidate_memory_skills();
        self.inner.emit_snapshot();
        if enabled {
            Ok(format!("已启用技能「{target}」"))
        } else {
            Ok(format!("已停用技能「{target}」"))
        }
    }

    /// Reveal a memory or skill asset in the OS shell, creating missing
    /// directories and seeding `MEMORY.md` / `SOUL.md` as needed.
    pub fn open_local_asset_path(&self, raw_path: &str) -> Result<(), String> {
        let target = prepare_local_asset_path(
            &self.inner.paths,
            self.inner.shared_skills_dir.as_deref(),
            raw_path,
        )?;
        self.inner.invalidate_memory_skills();
        self.inner.emit_snapshot();
        open_local_path_with_system(&target)
    }

    // ---- drafts, scroll, session commands --------------------------------

    pub fn save_draft(&self, session_id: &str, content: &str) -> Result<(), String> {
        self.save_draft_with_attachments(session_id, content, &[], 0)
    }

    /// Persist the composer draft including image attachments and its
    /// monotonic next image ordinal. Empty text with no attachments deletes
    /// the draft row.
    pub fn save_draft_with_attachments(
        &self,
        session_id: &str,
        content: &str,
        attachments: &[ImageAttachment],
        next_number: u32,
    ) -> Result<(), String> {
        if content.is_empty() && attachments.is_empty() {
            self.inner
                .store
                .delete_draft(session_id)
                .map_err(|error| error.to_string())?;
        } else {
            self.inner
                .store
                .save_draft_with_attachments(session_id, content, attachments, next_number)
                .map_err(|error| error.to_string())?;
        }
        Ok(())
    }

    pub fn save_scroll_anchor(
        &self,
        session_id: &str,
        anchor: Option<String>,
    ) -> Result<(), String> {
        self.inner
            .store
            .set_scroll_anchor(session_id, anchor.as_deref())
            .map_err(|error| error.to_string())
    }

    pub fn new_session(&self) -> Result<SessionInfo, String> {
        let session = self
            .inner
            .store
            .create_session(DEFAULT_SESSION_TITLE)
            .map_err(|error| format!("创建会话失败：{error}"))?;
        self.inner.coordinator.register_session(session.clone());
        self.inner
            .store
            .switch_active_session(&session.id, None)
            .map_err(|error| format!("切换活跃会话失败：{error}"))?;
        self.inner
            .coordinator
            .switch_session(&session.id)
            .map_err(|error| format!("切换活跃会话失败：{error}"))?;
        self.inner.emit_snapshot();
        Ok(session)
    }

    pub fn switch_session(&self, session_id: &str) -> Result<(), String> {
        if self.inner.coordinator.session(session_id).is_none() {
            return Err(format!("会话不存在：{session_id}"));
        }
        self.inner
            .store
            .switch_active_session(session_id, None)
            .map_err(|error| format!("切换活跃会话失败：{error}"))?;
        self.inner
            .coordinator
            .switch_session(session_id)
            .map_err(|error| format!("切换活跃会话失败：{error}"))?;
        self.inner.emit_snapshot();
        Ok(())
    }

    fn resolve_workspace_selection(
        &self,
        folder: Option<&Path>,
    ) -> Result<(Option<PathBuf>, WorkspaceRoot), String> {
        let selected = match folder {
            Some(path) => self
                .inner
                .paths
                .validate_workspace_root(path, self.inner.shared_skills_dir.as_deref())
                .map_err(|error| error.to_string())?,
            None => {
                let default_root = self.inner.paths.default_workspace_root();
                std::fs::create_dir_all(&default_root)
                    .map_err(|error| format!("创建默认工作区失败：{error}"))?;
                self.inner
                    .paths
                    .validate_workspace_root(&default_root, self.inner.shared_skills_dir.as_deref())
                    .map_err(|error| error.to_string())?
            }
        };
        let stored = if selected.is_default {
            None
        } else {
            Some(selected.path.clone())
        };
        Ok((stored, selected))
    }

    /// Change the workspace root for a session.
    ///
    /// - Before the first message (including a draft-only session), the
    ///   session is updated in place and its draft/history are untouched.
    /// - Once the session has any message, active run, or queued message, a
    ///   new session is created with the selected root and becomes active; the
    ///   original session keeps its workspace, draft, history and runs.
    /// - `folder = None` restores the built-in default workspace.
    /// - Invalid, missing, or protected directories are rejected before any
    ///   state mutation. A stored root that later disappears is never silently
    ///   replaced by the default.
    pub fn set_session_workspace(
        &self,
        session_id: Option<&str>,
        folder: Option<&Path>,
    ) -> Result<WorkspaceChangeView, String> {
        let _lifecycle = lock(&self.inner.lifecycle_lock);
        let (stored, _selected) = self.resolve_workspace_selection(folder)?;
        let target_id = match session_id.filter(|id| !id.is_empty()) {
            Some(id) => {
                if self.inner.coordinator.session(id).is_none() {
                    match self.inner.store.get_session(id) {
                        Ok(Some(session)) => self.inner.coordinator.register_session(session),
                        Ok(None) => return Err(format!("会话不存在：{id}")),
                        Err(error) => return Err(format!("读取会话失败：{error}")),
                    }
                }
                id.to_string()
            }
            None => match self.inner.coordinator.active_session_id() {
                Some(id) if self.inner.coordinator.session(&id).is_some() => id,
                _ => self.inner.create_default_session()?,
            },
        };
        let messages = self
            .inner
            .store
            .list_messages(&target_id)
            .map_err(|error| format!("读取历史失败：{error}"))?;
        let active_run = self
            .inner
            .coordinator
            .active_run(&target_id)
            .map_err(|error| format!("读取运行状态失败：{error}"))?;
        let queued = self
            .inner
            .coordinator
            .queued_messages(&target_id)
            .unwrap_or_default();
        let has_conversation = !messages.is_empty() || active_run.is_some() || !queued.is_empty();
        let (result_session_id, created_new) = if has_conversation {
            let mut session = SessionInfo::new(DEFAULT_SESSION_TITLE, Utc::now());
            session.workspace_root = stored.clone();
            self.inner
                .store
                .insert_session(&session)
                .map_err(|error| format!("创建会话失败：{error}"))?;
            self.inner.coordinator.register_session(session.clone());
            self.inner
                .store
                .switch_active_session(&session.id, None)
                .map_err(|error| format!("切换活跃会话失败：{error}"))?;
            self.inner
                .coordinator
                .switch_session(&session.id)
                .map_err(|error| format!("切换活跃会话失败：{error}"))?;
            (session.id, true)
        } else {
            self.inner
                .store
                .update_session_workspace(&target_id, stored.as_deref())
                .map_err(|error| format!("保存工作区失败：{error}"))?;
            self.inner
                .coordinator
                .set_session_workspace(&target_id, stored.clone())
                .map_err(|error| format!("保存工作区失败：{error}"))?;
            (target_id, false)
        };
        let workspace = self
            .inner
            .coordinator
            .session(&result_session_id)
            .map(|session| self.inner.workspace_view(session.workspace_root.as_deref()))
            .unwrap_or_else(|| self.inner.workspace_view(stored.as_deref()));
        self.inner.emit_snapshot();
        Ok(WorkspaceChangeView {
            session_id: result_session_id,
            created_new,
            relocated: false,
            workspace,
        })
    }

    /// Explicitly repair the original session in place when its stored
    /// workspace root is no longer usable.
    ///
    /// This is intentionally narrower than [`Self::set_session_workspace`]:
    /// - only allowed when the current root is unavailable (a valid root still
    ///   uses the normal picker, which creates a new session once history
    ///   exists);
    /// - rejected while the session has an active run;
    /// - the replacement root must pass the same validation as normal selection
    ///   (missing/protected roots are rejected without mutation);
    /// - history, draft and queued items stay on the same session. A non-empty
    ///   queue is forced to stay paused so repair never replays queued prompts
    ///   implicitly; the user resumes it explicitly after reviewing the new
    ///   root.
    pub fn relocate_session_workspace(
        &self,
        session_id: Option<&str>,
        folder: Option<&Path>,
    ) -> Result<WorkspaceChangeView, String> {
        let _lifecycle = lock(&self.inner.lifecycle_lock);
        let target_id = match session_id.filter(|id| !id.is_empty()) {
            Some(id) => {
                if self.inner.coordinator.session(id).is_none() {
                    match self.inner.store.get_session(id) {
                        Ok(Some(session)) => self.inner.coordinator.register_session(session),
                        Ok(None) => return Err(format!("会话不存在：{id}")),
                        Err(error) => return Err(format!("读取会话失败：{error}")),
                    }
                }
                id.to_string()
            }
            None => {
                let id = self
                    .inner
                    .coordinator
                    .active_session_id()
                    .ok_or_else(|| "当前没有可重新定位工作区的会话".to_string())?;
                if self.inner.coordinator.session(&id).is_none() {
                    match self.inner.store.get_session(&id) {
                        Ok(Some(session)) => self.inner.coordinator.register_session(session),
                        Ok(None) => return Err(format!("会话不存在：{id}")),
                        Err(error) => return Err(format!("读取会话失败：{error}")),
                    }
                }
                id
            }
        };
        let current = self
            .inner
            .coordinator
            .session(&target_id)
            .map(|session| self.inner.workspace_view(session.workspace_root.as_deref()))
            .ok_or_else(|| format!("会话不存在：{target_id}"))?;
        if current.available {
            return Err(
                "原工作区仍可用：请在菜单中选择“选择文件夹”更改工作区，重新定位仅用于修复失效的原工作区"
                    .to_string(),
            );
        }
        let coordinated_active = self
            .inner
            .coordinator
            .active_run(&target_id)
            .map_err(|error| format!("读取运行状态失败：{error}"))?
            .is_some();
        let runtime_active = {
            let runtime = lock(&self.inner.runtime);
            runtime.active_runs.contains_key(&target_id)
        };
        if coordinated_active || runtime_active {
            return Err("当前会话仍在运行：请先等待任务完成或停止，再重新定位原工作区".to_string());
        }
        let (stored, _selected) = self.resolve_workspace_selection(folder)?;
        self.inner
            .store
            .update_session_workspace(&target_id, stored.as_deref())
            .map_err(|error| format!("保存工作区失败：{error}"))?;
        self.inner
            .coordinator
            .set_session_workspace(&target_id, stored.clone())
            .map_err(|error| format!("保存工作区失败：{error}"))?;
        let queued = self
            .inner
            .coordinator
            .queued_messages(&target_id)
            .unwrap_or_default();
        if !queued.is_empty() {
            self.inner
                .coordinator
                .pause_queue(&target_id)
                .map_err(|error| format!("暂停队列失败：{error}"))?;
            self.inner
                .store
                .set_queue_paused(&target_id, true)
                .map_err(|error| format!("保存队列状态失败：{error}"))?;
        }
        let workspace = self.inner.workspace_view(stored.as_deref());
        self.inner.emit_snapshot();
        Ok(WorkspaceChangeView {
            session_id: target_id,
            created_new: false,
            relocated: true,
            workspace,
        })
    }

    /// Search real SQLite history. Empty query lists all sessions.
    pub fn search_sessions(&self, query: &str) -> Result<Vec<SessionSummary>, String> {
        let hits = self
            .inner
            .store
            .search_sessions(query)
            .map_err(|error| format!("搜索会话失败：{error}"))?;
        let (mut summaries, _) = self.inner.persisted_summaries(hits);
        self.inner.overlay_queue_lengths(&mut summaries);
        Ok(summaries)
    }

    // ---- model settings ---------------------------------------------------

    pub fn save_model_settings(&self, input: ModelSettingsInput) -> Result<(), String> {
        let endpoint = validate_endpoint(&input.endpoint, "Base URL")?;
        let model_name = input.model_name.trim();
        if model_name.is_empty() {
            return Err("请填写模型名称".to_string());
        }
        let mut config = self.config();
        if config.model_providers.is_empty() {
            if input.clear_api_key {
                let _ = self.inner.credentials.delete(MODEL_CREDENTIAL_REF);
                config.model.credential_ref = None;
            } else if !input.api_key.trim().is_empty() {
                self.inner
                    .credentials
                    .set(MODEL_CREDENTIAL_REF, input.api_key.trim())
                    .map_err(|error| format!("保存 API Key 到凭据管理器失败：{error}"))?;
                config.model.credential_ref = Some(MODEL_CREDENTIAL_REF.to_string());
            }
            config.model.endpoint = endpoint;
            config.model.model_name = model_name.to_string();
        } else {
            let active_id = config
                .resolved_active_model()
                .map(|active| active.provider_id)
                .unwrap_or_else(|| config.model_providers[0].id.clone());
            if let Some(provider) = config
                .model_providers
                .iter_mut()
                .find(|provider| provider.id == active_id)
            {
                let cred_ref = provider
                    .credential_ref
                    .clone()
                    .unwrap_or_else(|| model_provider_credential_ref(&provider.id));
                if input.clear_api_key {
                    let _ = self.inner.credentials.delete(&cred_ref);
                    provider.credential_ref = None;
                } else if !input.api_key.trim().is_empty() {
                    self.inner
                        .credentials
                        .set(&cred_ref, input.api_key.trim())
                        .map_err(|error| format!("保存 API Key 到凭据管理器失败：{error}"))?;
                    provider.credential_ref = Some(cred_ref);
                }
                provider.endpoint = endpoint;
                if !provider
                    .models
                    .iter()
                    .any(|existing| existing == model_name)
                {
                    provider.models.push(model_name.to_string());
                }
                config.active_model = Some(ActiveModelRef {
                    provider_id: provider.id.clone(),
                    model_name: model_name.to_string(),
                });
            }
            config.sync_legacy_model_mirror();
        }
        config
            .validate()
            .map_err(|error| format!("配置校验失败：{error}"))?;
        self.inner
            .config_store
            .save(&config)
            .map_err(|error| format!("保存 config.toml 失败：{error}"))?;
        *lock(&self.inner.config) = config;
        self.inner.emit_snapshot();
        self.inner.emit(BackendEvent::Notice(Notice {
            level: NoticeLevel::Info,
            message: "模型配置已保存".to_string(),
            action: None,
        }));
        Ok(())
    }

    pub fn save_model_provider(&self, input: ModelProviderInput) -> Result<String, String> {
        let endpoint = validate_endpoint(&input.endpoint, "Base URL")?;
        let models = deduplicate_model_ids(&input.models);
        if models.is_empty() {
            return Err("请至少添加一个模型 ID".to_string());
        }

        let mut config = self.config();
        materialize_model_providers(&mut config);

        let requested_id = input
            .id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_string);
        let existing_index = requested_id.as_ref().and_then(|target_id| {
            config
                .model_providers
                .iter()
                .position(|provider| provider.id.eq_ignore_ascii_case(target_id))
        });
        let provider_id = if let Some(idx) = existing_index {
            config.model_providers[idx].id.clone()
        } else if let Some(explicit) = requested_id {
            explicit
        } else {
            allocate_provider_id(&config.model_providers, &input.name, &endpoint)
        };

        let previous_ref = existing_index
            .and_then(|idx| config.model_providers[idx].credential_ref.clone())
            .filter(|reference| !reference.trim().is_empty());
        let canonical_ref = previous_ref
            .clone()
            .unwrap_or_else(|| model_provider_credential_ref(&provider_id));
        let credential_ref = if input.clear_api_key {
            let _ = self.inner.credentials.delete(&canonical_ref);
            if let Some(prev) = &previous_ref {
                let _ = self.inner.credentials.delete(prev);
            }
            None
        } else if !input.api_key.trim().is_empty() {
            self.inner
                .credentials
                .set(&canonical_ref, input.api_key.trim())
                .map_err(|error| format!("保存 API Key 到凭据管理器失败：{error}"))?;
            Some(canonical_ref)
        } else {
            previous_ref
        };

        let display_name = if input.name.trim().is_empty() {
            default_provider_display_name(&endpoint, &provider_id)
        } else {
            input.name.trim().to_string()
        };

        let previous_image_input =
            existing_index.and_then(|idx| config.model_providers[idx].image_input);
        let updated = ModelProviderConfig {
            id: provider_id.clone(),
            name: display_name,
            endpoint,
            credential_ref,
            models: models.clone(),
            image_input: previous_image_input,
        };
        if let Some(idx) = existing_index {
            config.model_providers[idx] = updated;
        } else {
            config.model_providers.push(updated);
        }

        if let Some(activate) = input
            .activate_model
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            && models.iter().any(|model| model == activate)
        {
            config.active_model = Some(ActiveModelRef {
                provider_id: provider_id.clone(),
                model_name: activate.to_string(),
            });
        } else if config.active_model.is_none() {
            config.active_model = Some(ActiveModelRef {
                provider_id: provider_id.clone(),
                model_name: models[0].clone(),
            });
        }

        config.sync_legacy_model_mirror();
        config
            .validate()
            .map_err(|error| format!("配置校验失败：{error}"))?;
        self.inner
            .config_store
            .save(&config)
            .map_err(|error| format!("保存 config.toml 失败：{error}"))?;
        *lock(&self.inner.config) = config;
        self.inner.emit_snapshot();
        self.inner.emit(BackendEvent::Notice(Notice {
            level: NoticeLevel::Info,
            message: "模型配置已保存".to_string(),
            action: None,
        }));
        Ok(provider_id)
    }

    pub fn delete_model_provider(&self, provider_id: &str) -> Result<(), String> {
        let target_id = provider_id.trim();
        if target_id.is_empty() {
            return Err("未指定要删除的服务商".to_string());
        }
        let mut config = self.config();
        materialize_model_providers(&mut config);
        let Some(index) = config
            .model_providers
            .iter()
            .position(|provider| provider.id.eq_ignore_ascii_case(target_id))
        else {
            return Err(format!("找不到服务商：{target_id}"));
        };
        let removed = config.model_providers.remove(index);
        if let Some(reference) = removed.credential_ref.as_deref() {
            let _ = self.inner.credentials.delete(reference);
        }
        let canonical = model_provider_credential_ref(&removed.id);
        let _ = self.inner.credentials.delete(&canonical);
        if config.model_providers.is_empty() {
            config.active_model = None;
            config.model = metis_core::ModelConfig::default();
        } else {
            config.sync_legacy_model_mirror();
        }
        config
            .validate()
            .map_err(|error| format!("配置校验失败：{error}"))?;
        self.inner
            .config_store
            .save(&config)
            .map_err(|error| format!("保存 config.toml 失败：{error}"))?;
        *lock(&self.inner.config) = config;
        self.inner.emit_snapshot();
        self.inner.emit(BackendEvent::Notice(Notice {
            level: NoticeLevel::Info,
            message: format!("已删除服务商：{}", removed.display_name()),
            action: None,
        }));
        Ok(())
    }

    pub fn clear_provider_key(&self, provider_id: &str) -> Result<(), String> {
        let target_id = provider_id.trim();
        let mut config = self.config();
        if config.model_providers.is_empty() {
            return self.clear_model_key();
        }
        let Some(provider) = config
            .model_providers
            .iter_mut()
            .find(|provider| provider.id.eq_ignore_ascii_case(target_id))
        else {
            return Err(format!("找不到服务商：{target_id}"));
        };
        if let Some(reference) = provider.credential_ref.take() {
            let _ = self.inner.credentials.delete(&reference);
        }
        let canonical = model_provider_credential_ref(&provider.id);
        let _ = self.inner.credentials.delete(&canonical);
        config.sync_legacy_model_mirror();
        self.inner
            .config_store
            .save(&config)
            .map_err(|error| format!("保存 config.toml 失败：{error}"))?;
        *lock(&self.inner.config) = config;
        self.inner.emit_snapshot();
        Ok(())
    }

    pub fn select_active_model(
        &self,
        provider_id: &str,
        model_name: &str,
    ) -> Result<String, String> {
        let target_provider = provider_id.trim();
        let target_model = model_name.trim();
        if target_provider.is_empty() || target_model.is_empty() {
            return Err("请选择有效的服务商和模型".to_string());
        }
        let mut config = self.config();
        materialize_model_providers(&mut config);
        let Some(provider) = config
            .model_providers
            .iter()
            .find(|provider| provider.id.eq_ignore_ascii_case(target_provider))
        else {
            return Err(format!("找不到服务商：{target_provider}"));
        };
        if !provider.models.iter().any(|model| model == target_model) {
            return Err(format!(
                "服务商 {} 下不存在模型 {target_model}",
                provider.display_name()
            ));
        }
        let resolved_provider_id = provider.id.clone();
        let provider_label = provider.display_name();
        config.active_model = Some(ActiveModelRef {
            provider_id: resolved_provider_id,
            model_name: target_model.to_string(),
        });
        config.sync_legacy_model_mirror();
        config
            .validate()
            .map_err(|error| format!("配置校验失败：{error}"))?;
        self.inner
            .config_store
            .save(&config)
            .map_err(|error| format!("保存 config.toml 失败：{error}"))?;
        *lock(&self.inner.config) = config;
        self.inner.emit_snapshot();
        let short = model_short_name(target_model, MODEL_LABEL_MAX_CHARS);
        self.inner.emit(BackendEvent::Notice(Notice {
            level: NoticeLevel::Info,
            message: format!("已切换模型：{short}（{provider_label}）"),
            action: None,
        }));
        Ok(format!("{short} · {provider_label}"))
    }

    pub fn clear_model_key(&self) -> Result<(), String> {
        let mut config = self.config();
        if let Some(active) = config.resolved_active_model()
            && !config.model_providers.is_empty()
        {
            return self.clear_provider_key(&active.provider_id);
        }
        let _ = self.inner.credentials.delete(MODEL_CREDENTIAL_REF);
        if let Some(reference) = config.model.credential_ref.take() {
            let _ = self.inner.credentials.delete(&reference);
        }
        self.inner
            .config_store
            .save(&config)
            .map_err(|error| format!("保存 config.toml 失败：{error}"))?;
        *lock(&self.inner.config) = config;
        self.inner.emit_snapshot();
        Ok(())
    }

    pub fn test_model_settings(&self, input: ModelSettingsInput) {
        self.test_provider_model(TestProviderModelInput {
            provider_id: None,
            endpoint: input.endpoint,
            model_name: input.model_name,
            api_key: input.api_key,
            clear_api_key: input.clear_api_key,
        });
    }

    pub fn test_provider_model(&self, input: TestProviderModelInput) {
        let endpoint = input.endpoint.trim().to_string();
        let model_name = input.model_name.trim().to_string();
        let config = self.config();
        let key = if !input.api_key.trim().is_empty() {
            Some(input.api_key.trim().to_string())
        } else if input.clear_api_key {
            None
        } else if let Some(provider_id) = input.provider_id.as_deref() {
            self.inner.provider_api_key_by_id(&config, provider_id)
        } else {
            self.inner.model_api_key(&config)
        };
        let inner = self.inner.clone();
        self.inner.handle.spawn(async move {
            let result = match key {
                Some(key) => test_model_connection(&endpoint, &model_name, &key).await,
                None => ConnectionTestResult {
                    ok: false,
                    kind: Some(metis_agent::ConnectionErrorKind::InvalidConfig),
                    http_status: None,
                    elapsed_ms: 0,
                    message: "请先填写 API Key（留空时使用已保存的密钥）。".to_string(),
                },
            };
            let _ = inner.event_tx.send(BackendEvent::ModelTest(result));
        });
    }

    pub fn fetch_provider_models(&self, input: FetchModelsInput) {
        let endpoint = input.endpoint.trim().to_string();
        let provider_id = input.provider_id.clone();
        let config = self.config();
        let key = if !input.api_key.trim().is_empty() {
            Some(input.api_key.trim().to_string())
        } else if input.clear_api_key {
            None
        } else if let Some(id) = provider_id.as_deref() {
            self.inner.provider_api_key_by_id(&config, id)
        } else {
            None
        };
        let inner = self.inner.clone();
        self.inner.handle.spawn(async move {
            let result = fetch_provider_models(&endpoint, key.as_deref()).await;
            let _ = inner.event_tx.send(BackendEvent::ModelsFetched {
                provider_id,
                result,
            });
        });
    }

    // ---- MCP settings -----------------------------------------------------

    /// Create (`original = None`) or update/rename (`original = Some(name)`) a
    /// single MCP server without disturbing other servers. Saving never
    /// confirms or auto-trusts a stdio command: untrusted stdio servers stay
    /// gated until the user explicitly confirms execution.
    pub fn save_mcp_server(
        &self,
        original: Option<String>,
        input: McpSettingsInput,
    ) -> Result<(), String> {
        let config = self.config();
        let old_index = match original.as_deref() {
            Some(original_name) => Some(
                mcp_server_index(&config.mcp_servers, original_name)
                    .ok_or_else(|| format!("找不到 MCP 服务：{}", original_name.trim()))?,
            ),
            None => None,
        };
        let old_name_lower = old_index
            .and_then(|index| config.mcp_servers.get(index))
            .map(|server| server.name.trim().to_ascii_lowercase());
        let staged = self
            .inner
            .stage_mcp_server(original.as_deref(), &input, &config)?;

        // Batch-write credentials first with full rollback on partial failure.
        let mut written: Vec<(String, Option<String>)> = Vec::new();
        for (target, secret) in &staged.credential_writes {
            let previous = match self.inner.credentials.get(target) {
                Ok(value) => value,
                Err(error) => {
                    self.inner.rollback_credential_writes(&written);
                    return Err(format!("读取 MCP 凭据失败：{error}"));
                }
            };
            if previous.as_deref() != Some(secret.as_str()) {
                if let Err(error) = self.inner.credentials.set(target, secret) {
                    self.inner.rollback_credential_writes(&written);
                    return Err(format!("保存 MCP 凭据到凭据管理器失败：{error}"));
                }
                written.push((target.clone(), previous));
            }
        }

        let server = staged.server.clone();
        let mut next_config = config.clone();
        match old_index {
            Some(index) => next_config.mcp_servers[index] = server.clone(),
            None => next_config.mcp_servers.push(server.clone()),
        }
        let validation = validate_mcp_config_names(&next_config.mcp_servers)
            .map_err(|error| format!("配置校验失败：{error}"))
            .and_then(|()| {
                next_config
                    .validate()
                    .map_err(|error| format!("配置校验失败：{error}"))
            });
        if let Err(error) = validation {
            self.inner.rollback_credential_writes(&written);
            return Err(error);
        }
        if let Err(error) = self.inner.config_store.save(&next_config) {
            self.inner.rollback_credential_writes(&written);
            return Err(format!("保存 config.toml 失败：{error}"));
        }
        *lock(&self.inner.config) = next_config.clone();

        // Clean up only retired MCP-owned refs that are no longer referenced
        // by any server's credential_ref or env_refs.
        for candidate in &staged.cleanup_candidates {
            if !is_mcp_credential_target(candidate) {
                continue;
            }
            if mcp_credential_ref_in_use(&next_config, candidate) {
                continue;
            }
            if let Err(error) = self.inner.credentials.delete(candidate) {
                tracing::warn!(%error, "failed to clean up retired MCP credential");
            }
        }

        // Maintain trust bindings: renames drop the old server-name trust, and
        // changing a stdio execution config drops any stale trust so old
        // commands cannot regain trust by reverting without confirmation.
        let name_lower = server.name.trim().to_ascii_lowercase();
        {
            let mut map = lock(&self.inner.mcp_trust).clone();
            let mut changed = false;
            if let Some(old_lower) = old_name_lower.filter(|old| old != &name_lower)
                && map.remove(&old_lower).is_some()
            {
                changed = true;
            }
            match server.transport_kind() {
                McpTransportKind::Stdio => {
                    let still_valid = staged
                        .execution_fingerprint
                        .as_deref()
                        .is_some_and(|fp| map.get(&name_lower).map(String::as_str) == Some(fp));
                    if !still_valid && map.remove(&name_lower).is_some() {
                        changed = true;
                    }
                }
                McpTransportKind::Http => {
                    if map.remove(&name_lower).is_some() {
                        changed = true;
                    }
                }
            }
            if changed {
                self.inner.replace_mcp_trust_map(map);
            }
        }

        self.inner.reconcile_mcp_runtime(&next_config);
        self.inner.emit_snapshot();
        self.inner.emit(BackendEvent::Notice(Notice {
            level: NoticeLevel::Info,
            message: "MCP 配置已保存".to_string(),
            action: None,
        }));
        Ok(())
    }

    /// Legacy single-server save: edits the matching server, or the first
    /// existing server when the name was changed in place, otherwise adds one.
    pub fn save_mcp_settings(&self, input: McpSettingsInput) -> Result<(), String> {
        let target_name = normalize_mcp_server_name(&input.server_name);
        let config = self.config();
        let original = mcp_server_index(&config.mcp_servers, &target_name)
            .map(|index| config.mcp_servers[index].name.clone())
            .or_else(|| config.mcp_servers.first().map(|server| server.name.clone()));
        self.save_mcp_server(original, input)
    }

    pub fn delete_mcp_server(&self, name: String) -> Result<(), String> {
        let target = name.trim();
        if target.is_empty() {
            return Err("未指定要删除的 MCP 服务".to_string());
        }
        let mut config = self.config();
        let index = mcp_server_index(&config.mcp_servers, target)
            .ok_or_else(|| format!("找不到 MCP 服务：{target}"))?;
        let removed = config.mcp_servers.remove(index);
        config
            .validate()
            .map_err(|error| format!("配置校验失败：{error}"))?;
        self.inner
            .config_store
            .save(&config)
            .map_err(|error| format!("保存 config.toml 失败：{error}"))?;
        *lock(&self.inner.config) = config.clone();

        // Only delete a credential target explicitly referenced by the removed
        // config entry (bearer token or env secrets) that is MCP-owned and not
        // referenced elsewhere.
        let mut refs_to_clean: Vec<String> = removed.credential_ref.iter().cloned().collect();
        refs_to_clean.extend(removed.env_refs.values().cloned());
        refs_to_clean.sort();
        refs_to_clean.dedup();
        for reference in refs_to_clean {
            if is_mcp_credential_target(&reference)
                && !mcp_credential_ref_in_use(&config, &reference)
                && let Err(error) = self.inner.credentials.delete(&reference)
            {
                tracing::warn!(%error, "failed to clean up deleted MCP server credential");
            }
        }

        self.inner.remove_mcp_trust(&removed.name);
        self.inner.reconcile_mcp_runtime(&config);
        self.inner.emit_snapshot();
        self.inner.emit(BackendEvent::Notice(Notice {
            level: NoticeLevel::Info,
            message: format!("已删除 MCP 服务：{}", removed.name),
            action: None,
        }));
        Ok(())
    }

    pub fn set_mcp_enabled(&self, name: String, enabled: bool) -> Result<(), String> {
        self.set_mcp_enabled_confirmed(name, enabled, false)
    }

    pub fn set_mcp_enabled_confirmed(
        &self,
        name: String,
        enabled: bool,
        confirm_execution: bool,
    ) -> Result<(), String> {
        let target = name.trim();
        if target.is_empty() {
            return Err("未指定 MCP 服务".to_string());
        }
        let mut config = self.config();
        let index = mcp_server_index(&config.mcp_servers, target)
            .ok_or_else(|| format!("找不到 MCP 服务：{target}"))?;
        if config.mcp_servers[index].enabled == enabled {
            // Confirming an already-enabled but untrusted stdio server from
            // the "确认并运行" action must also connect it.
            if enabled && confirm_execution {
                self.confirm_and_record_saved_trust(&config.mcp_servers[index])?;
                self.inner.reconcile_mcp_runtime(&config);
                self.inner.emit_snapshot();
            }
            return Ok(());
        }
        if enabled {
            self.validate_enableable_server(&config.mcp_servers[index], confirm_execution)?;
        }
        config.mcp_servers[index].enabled = enabled;
        config
            .validate()
            .map_err(|error| format!("配置校验失败：{error}"))?;
        self.inner
            .config_store
            .save(&config)
            .map_err(|error| format!("保存 config.toml 失败：{error}"))?;
        *lock(&self.inner.config) = config.clone();
        self.inner.reconcile_mcp_runtime(&config);
        self.inner.emit_snapshot();
        Ok(())
    }

    /// Explicitly confirm and start a saved, enabled stdio server (used by the
    /// detail banner when an imported/saved local command is awaiting trust).
    pub fn confirm_mcp_execution(&self, name: String) -> Result<(), String> {
        self.set_mcp_enabled_confirmed(name, true, true)
    }

    fn confirm_and_record_saved_trust(&self, server: &McpServerConfig) -> Result<(), String> {
        if server.transport_kind() != McpTransportKind::Stdio {
            return Ok(());
        }
        validate_stdio_command_cwd(server.command.as_deref(), server.cwd.as_deref())?;
        let env_values = self.inner.resolve_saved_stdio_env(server)?;
        let fingerprint = mcp_execution_fingerprint(server, &env_values);
        self.inner.record_mcp_trust(&server.name, &fingerprint)
    }

    fn validate_enableable_server(
        &self,
        server: &McpServerConfig,
        confirm_execution: bool,
    ) -> Result<(), String> {
        match server.transport_kind() {
            McpTransportKind::Http => {
                let endpoint = server
                    .endpoint
                    .as_deref()
                    .map(str::trim)
                    .unwrap_or_default();
                if endpoint.is_empty() {
                    return Err(
                        "请填写 MCP Endpoint URL（例如 http://127.0.0.1:8787/mcp）".to_string()
                    );
                }
                validate_mcp_endpoint(endpoint, "MCP Endpoint URL")?;
                Ok(())
            }
            McpTransportKind::Stdio => {
                validate_stdio_command_cwd(server.command.as_deref(), server.cwd.as_deref())?;
                if self.inner.is_stdio_trusted(server) {
                    return Ok(());
                }
                if !confirm_execution {
                    return Err(
                        "本地命令尚未确认：请先核对完整命令与参数并确认后再启用，不能通过保存或启动自动批准"
                            .to_string(),
                    );
                }
                self.confirm_and_record_saved_trust(server)
            }
        }
    }

    pub fn clear_mcp_token(&self) -> Result<(), String> {
        let mut config = self.config();
        if config.mcp_servers.is_empty() {
            // No configured server owns a token here; never probe or delete an
            // unrelated credential merely named after the default server.
            self.inner.emit_snapshot();
            return Ok(());
        }
        let removed_ref = config.mcp_servers[0]
            .credential_ref
            .take()
            .filter(|reference| !reference.trim().is_empty());
        config
            .validate()
            .map_err(|error| format!("配置校验失败：{error}"))?;
        self.inner
            .config_store
            .save(&config)
            .map_err(|error| format!("保存 config.toml 失败：{error}"))?;
        *lock(&self.inner.config) = config.clone();
        if let Some(candidate) = removed_ref.as_deref()
            && is_mcp_credential_target(candidate)
            && !mcp_credential_ref_in_use(&config, candidate)
            && let Err(error) = self.inner.credentials.delete(candidate)
        {
            tracing::warn!(%error, "failed to clear MCP token credential");
        }
        self.inner.reconcile_mcp_runtime(&config);
        self.inner.emit_snapshot();
        Ok(())
    }

    /// Test an unsaved MCP draft without confirming command execution. Local
    /// stdio drafts that are not already trusted are rejected without spawning
    /// any process. Use `test_mcp_server_with_confirmation` after an explicit
    /// user confirmation dialog.
    pub fn test_mcp_server(
        &self,
        request_id: u64,
        original: Option<String>,
        input: McpSettingsInput,
    ) {
        self.test_mcp_server_with_confirmation(request_id, original, input, false);
    }

    pub fn test_mcp_server_with_confirmation(
        &self,
        request_id: u64,
        original: Option<String>,
        input: McpSettingsInput,
        confirm_execution: bool,
    ) {
        let fail_now = |name: String, state: McpStateView, message: String| {
            self.emit_mcp_test_report(McpTestReport {
                request_id,
                ok: false,
                server_name: name,
                elapsed_ms: 0,
                state,
                message,
                catalog: Vec::new(),
            });
        };

        let name = normalize_mcp_server_name(&input.server_name);
        let config = self.config();
        let staged = match self
            .inner
            .stage_mcp_server(original.as_deref(), &input, &config)
        {
            Ok(staged) => staged,
            Err(message) => {
                fail_now(name, McpStateView::NotConfigured, message);
                return;
            }
        };

        if staged.server.transport_kind() == McpTransportKind::Stdio {
            let Some(fingerprint) = staged.execution_fingerprint.clone() else {
                fail_now(
                    name,
                    McpStateView::AwaitingTrust,
                    "本地命令指纹缺失，未启动任何进程".to_string(),
                );
                return;
            };
            let key = name.to_ascii_lowercase();
            let already_trusted =
                self.inner.mcp_trusted_fingerprint(&key).as_deref() == Some(fingerprint.as_str());
            if !already_trusted && !confirm_execution {
                fail_now(
                    name,
                    McpStateView::AwaitingTrust,
                    "本地命令尚未确认，未启动任何进程。请先核对完整命令、参数与工作目录并确认后重试"
                        .to_string(),
                );
                return;
            }
            if confirm_execution
                && let Err(message) = self.inner.record_mcp_trust(&name, &fingerprint)
            {
                fail_now(
                    name,
                    McpStateView::Degraded {
                        reason: message.clone(),
                        allowed_tools: Vec::new(),
                        missing_whitelist: Vec::new(),
                    },
                    message,
                );
                return;
            }
        }

        let tools = staged.server.allowed_tools.clone();
        let agent_config = build_agent_mcp_config(
            &name,
            &staged.server,
            &staged.env_values,
            staged.bearer_token.as_deref(),
        );

        let matches_saved = config
            .mcp_servers
            .iter()
            .find(|saved| {
                original
                    .as_deref()
                    .and_then(|original_name| mcp_server_index(&config.mcp_servers, original_name))
                    .is_some_and(|index| {
                        config.mcp_servers.get(index).map(|s| s.name.as_str())
                            == Some(saved.name.as_str())
                    })
            })
            .is_some_and(|saved| {
                saved.name.trim() == name
                    && saved.transport_kind() == staged.server.transport_kind()
                    && saved.endpoint.as_deref().map(str::trim) == staged.server.endpoint.as_deref()
                    && saved.command.as_deref().map(str::trim) == staged.server.command.as_deref()
                    && saved.args == staged.server.args
                    && saved.cwd.as_deref().map(str::trim) == staged.server.cwd.as_deref()
                    && saved.env_refs == staged.server.env_refs
                    && saved.allowed_tools == tools
                    && saved.enabled == input.enabled
                    && input.bearer_token.trim().is_empty()
                    && !input.clear_token
                    && input.env.iter().all(|row| row.value.is_empty())
            });

        let key = name.to_ascii_lowercase();
        if matches_saved {
            let live = {
                let runtime = lock(&self.inner.runtime);
                runtime
                    .mcp
                    .servers
                    .get(&key)
                    .map(|entry| (Arc::clone(&entry.service), entry.generation))
            };
            if let Some((service, generation)) = live {
                let inner = self.inner.clone();
                let server_name = name.clone();
                self.inner.handle.spawn(async move {
                    let started = Instant::now();
                    // Healthy live services refresh in place. If refresh fails
                    // (notably after a startup connection failure left the
                    // service without a client), reconnect only this server
                    // using the same unified transport config builder.
                    let report = match service.refresh().await {
                        Ok(connection_report) => {
                            let catalog = service.discovered_tools().await;
                            report_to_mcp_test(
                                request_id,
                                &connection_report,
                                started.elapsed(),
                                catalog,
                            )
                        }
                        Err(_) => match service.connect(agent_config).await {
                            Ok(connection_report) => {
                                let catalog = service.discovered_tools().await;
                                report_to_mcp_test(
                                    request_id,
                                    &connection_report,
                                    started.elapsed(),
                                    catalog,
                                )
                            }
                            Err(error) => {
                                let message =
                                    format!("重连 MCP 服务 '{server_name}' 失败：{error}");
                                let state = McpStateView::Degraded {
                                    reason: message.clone(),
                                    allowed_tools: Vec::new(),
                                    missing_whitelist: Vec::new(),
                                };
                                McpTestReport {
                                    request_id,
                                    ok: false,
                                    server_name: server_name.clone(),
                                    elapsed_ms: elapsed_ms(started),
                                    state,
                                    message,
                                    catalog: Vec::new(),
                                }
                            }
                        },
                    };
                    let next_state = report.state.clone();
                    let updated = {
                        let mut runtime = lock(&inner.runtime);
                        if let Some(entry) = runtime.mcp.servers.get_mut(&key)
                            && entry.generation == generation
                            && Arc::ptr_eq(&entry.service, &service)
                        {
                            entry.view = next_state;
                            true
                        } else {
                            false
                        }
                    };
                    if updated {
                        inner.emit_snapshot();
                    } else {
                        service.disconnect().await;
                    }
                    let _ = inner.event_tx.send(BackendEvent::McpTest(report));
                });
                return;
            }
        }

        // Isolated temporary connection: never mutates config, shared
        // credentials or other servers' live connections, and always
        // disconnects (killing the child Job Object) before finishing.
        let mut isolated_server = staged.server.clone();
        isolated_server.enabled = true;
        let policy = build_policy_for_server(&isolated_server);
        let service = Arc::new(McpService::new(policy).with_call_timeout(MCP_CONNECT_TIMEOUT));
        let inner = self.inner.clone();
        // Let unified reconcile own persistent connections after the isolated
        // test disconnects (e.g. a just-confirmed stdio server that was saved
        // with non-empty draft env rows or had no live runtime entry). Reconcile
        // is signature-gated, so unchanged live servers are untouched.
        let reconcile_after = Some(config.clone());
        self.inner.handle.spawn(async move {
            let started = Instant::now();
            let result = service.connect(agent_config).await;
            let catalog = service.discovered_tools().await;
            let report = match result {
                Ok(connection_report) => {
                    report_to_mcp_test(request_id, &connection_report, started.elapsed(), catalog)
                }
                Err(error) => {
                    let message = format!("连接 MCP 服务 '{name}' 失败：{error}");
                    McpTestReport {
                        request_id,
                        ok: false,
                        server_name: name.clone(),
                        elapsed_ms: elapsed_ms(started),
                        state: McpStateView::Degraded {
                            reason: message.clone(),
                            allowed_tools: Vec::new(),
                            missing_whitelist: Vec::new(),
                        },
                        message,
                        catalog,
                    }
                }
            };
            service.disconnect().await;
            if let Some(next_config) = reconcile_after {
                inner.reconcile_mcp_runtime(&next_config);
                inner.emit_snapshot();
            }
            let _ = inner.event_tx.send(BackendEvent::McpTest(report));
        });
    }

    /// Legacy single-server test entry point (request id 0).
    pub fn test_mcp_settings(&self, input: McpSettingsInput) {
        let target_name = normalize_mcp_server_name(&input.server_name);
        let config = self.config();
        let original = mcp_server_index(&config.mcp_servers, &target_name)
            .map(|index| config.mcp_servers[index].name.clone())
            .or_else(|| config.mcp_servers.first().map(|server| server.name.clone()));
        self.test_mcp_server(0, original, input);
    }

    fn emit_mcp_test_report(&self, report: McpTestReport) {
        let _ = self.inner.event_tx.send(BackendEvent::McpTest(report));
    }

    // ---- hotkey -----------------------------------------------------------

    pub fn save_hotkey_config(
        &self,
        primary: &str,
        alternatives: Vec<String>,
    ) -> Result<(), String> {
        let primary = primary.trim();
        if primary.is_empty() {
            return Err("快捷键不能为空".to_string());
        }
        let mut config = self.config();
        config.hotkey.primary = primary.to_string();
        config.hotkey.alternatives = alternatives
            .into_iter()
            .map(|item| item.trim().to_string())
            .filter(|item| !item.is_empty())
            .collect();
        config
            .validate()
            .map_err(|error| format!("快捷键配置校验失败：{error}"))?;
        self.inner
            .config_store
            .save(&config)
            .map_err(|error| format!("保存 config.toml 失败：{error}"))?;
        *lock(&self.inner.config) = config;
        self.inner.emit_snapshot();
        Ok(())
    }

    // ---- chat submission / runs ------------------------------------------

    pub fn submit_message(&self, content: String) -> Result<SubmitOutcomeView, SubmitError> {
        self.submit_message_with_attachments(content, Vec::new())
    }

    /// Submit a user message with optional image attachments. Attachment-only
    /// messages are allowed: their text content is synthesized from the
    /// numbered `#图片N` references. Image messages are never queued behind a
    /// busy run; the caller keeps the draft and is told to retry later.
    pub fn submit_message_with_attachments(
        &self,
        content: String,
        attachments: Vec<ImageAttachment>,
    ) -> Result<SubmitOutcomeView, SubmitError> {
        let (content, attachments) = normalize_submission(content, attachments)?;
        let trimmed = content.trim().to_string();
        if trimmed.is_empty() && attachments.is_empty() {
            return Err(SubmitError::Empty);
        }
        let config = self.config();
        if !config.is_model_configured() {
            return Err(SubmitError::ModelNotConfigured(
                "模型尚未配置：请点击“配置模型”填写 Base URL、模型名称并保存 API Key。".to_string(),
            ));
        }
        let api_key = self.inner.model_api_key(&config).ok_or_else(|| {
            SubmitError::ModelNotConfigured(
                "尚未保存 API Key：请在模型设置中填写 API Key 并保存。".to_string(),
            )
        })?;

        if let Some(message) = self.inner.vision_unsupported_message(&config, &attachments) {
            return Err(SubmitError::VisionUnsupported(message));
        }

        let session = self
            .inner
            .ensure_active_session(&trimmed)
            .map_err(SubmitError::Internal)?;
        let session_id = session.id.clone();
        let paths = self
            .inner
            .workspace_paths_for_session(&session_id)
            .map_err(SubmitError::WorkspaceUnavailable)?;
        validate_references(&paths, &attachments)?;
        let history = self
            .inner
            .store
            .list_messages(&session_id)
            .map_err(|error| SubmitError::Internal(format!("读取历史失败：{error}")))?;

        let outcome = if attachments.is_empty() {
            self.inner
                .coordinator
                .submit_message(&session_id, content.clone())
                .map_err(|error| SubmitError::Internal(format!("提交消息失败：{error}")))?
        } else {
            // Images cannot be carried by the queue; decide start-vs-busy
            // atomically under the coordinator lock so a race can never enter
            // the Queued branch and drop the attachments/draft.
            match self
                .inner
                .coordinator
                .submit_message_immediate(&session_id, content.clone())
            {
                Ok(run) => metis_core::SubmitOutcome::RunStarted(run),
                Err(metis_core::CoordinatorError::SessionBusy(_)) => {
                    return Err(SubmitError::Internal(
                        if attachments.iter().all(ImageAttachment::is_image) {
                            "当前会话正在生成或队列尚未清空；带图片的消息请在本轮结束后发送（草稿已保留）。"
                        } else {
                            "当前会话忙碌，请稍后发送附件和引用（草稿已保留）。"
                        }.to_string(),
                    ));
                }
                Err(error) => {
                    return Err(SubmitError::Internal(format!("提交消息失败：{error}")));
                }
            }
        };

        match outcome {
            metis_core::SubmitOutcome::Queued(item) => {
                debug_assert!(
                    attachments.is_empty(),
                    "image attachments must never enter the queue"
                );
                let paused = self
                    .inner
                    .coordinator
                    .queue_state(&session_id)
                    .map(|state| state == QueueState::Paused)
                    .unwrap_or(true);
                self.inner
                    .store
                    .insert_queued_message(&item, paused)
                    .map_err(|error| SubmitError::Internal(format!("保存队列失败：{error}")))?;
                let _ = self.inner.store.delete_draft(&session_id);
                let _ = self.inner.rename_if_default(&session_id, &trimmed);
                self.inner.emit_snapshot();
                Ok(SubmitOutcomeView::Queued {
                    session_id,
                    item_id: item.id,
                })
            }
            metis_core::SubmitOutcome::RunStarted(run) => {
                self.inner.persist_user_message(
                    &session_id,
                    &content,
                    run.created_at,
                    attachments.clone(),
                );
                let _ = self.inner.rename_if_default(&session_id, &trimmed);
                match self.inner.start_agent_run(
                    &config,
                    &api_key,
                    &session_id,
                    run,
                    content,
                    attachments,
                    history,
                ) {
                    Ok(()) => {
                        let run_id = self
                            .inner
                            .coordinator
                            .active_run(&session_id)
                            .ok()
                            .flatten()
                            .map(|run| run.id)
                            .unwrap_or_default();
                        self.inner.emit_snapshot();
                        Ok(SubmitOutcomeView::Started { session_id, run_id })
                    }
                    Err(error) => {
                        // start_agent_run already finalized the failed run.
                        self.inner.emit_snapshot();
                        Err(SubmitError::Internal(error))
                    }
                }
            }
        }
    }

    pub fn steer(&self, session_id: &str, content: String) -> Result<(), String> {
        let content = content.trim().to_string();
        if content.is_empty() {
            return Err("调整内容不能为空".to_string());
        }
        let active = {
            let runtime = lock(&self.inner.runtime);
            runtime.active_runs.get(session_id).cloned()
        };
        let Some(active) = active else {
            return Err("当前没有运行中的任务可以调整".to_string());
        };
        let inner = self.inner.clone();
        let session_id = session_id.to_string();
        self.inner.handle.spawn(async move {
            match active.adapter.steer(content.clone()).await {
                Ok(()) => {
                    let now = Utc::now();
                    let message = ChatMessage {
                        id: format!("notice-{}", Uuid::new_v4()),
                        session_id: session_id.clone(),
                        role: MessageRole::System,
                        content: format!("已调整当前任务：{content}"),
                        sources: Vec::new(),
                        format_version: CURRENT_MESSAGE_FORMAT_VERSION,
                        provider_metadata: None,
                        created_at: now,
                        attachments: Vec::new(),
                    };
                    let _ = inner.store.append_message(&message);
                    inner.emit_snapshot();
                    inner.emit(BackendEvent::Notice(Notice {
                        level: NoticeLevel::Info,
                        message: "已向当前任务发送调整指令".to_string(),
                        action: None,
                    }));
                }
                Err(error) => {
                    inner.emit(BackendEvent::Notice(Notice {
                        level: NoticeLevel::Warning,
                        message: format!("调整当前任务失败：{error}"),
                        action: None,
                    }));
                }
            }
        });
        Ok(())
    }

    pub fn cancel_active(&self, session_id: &str) -> Result<(), String> {
        self.inner.cancel_session_run(session_id)
    }

    /// Resolve a pending tool-approval request for a session. `approved = true`
    /// lets the waiting tool execute; `false` rejects it without dispatch.
    pub fn resolve_approval(
        &self,
        session_id: &str,
        tool_call_id: &str,
        approved: bool,
    ) -> Result<(), String> {
        let key = (session_id.to_string(), tool_call_id.to_string());
        let pending = lock(&self.inner.pending_approvals).remove(&key);
        let Some(pending) = pending else {
            return Err("没有待确认的工具调用（可能已处理或已取消）".to_string());
        };
        let delivered = pending.decision.send(approved).is_ok();
        self.inner.emit_snapshot();
        if delivered {
            Ok(())
        } else {
            Err("该审批请求已失效（运行可能已取消）".to_string())
        }
    }

    /// Switch the builtin-tool access mode immediately in memory and persist
    /// it atomically to `config.toml`. Switching to `FullAccess` also approves
    /// every currently pending approval request so an in-flight run proceeds
    /// without another confirmation.
    pub fn set_access_mode(&self, mode: AccessMode) -> Result<(), String> {
        let mut config = self.config();
        if config.access_mode != mode {
            config.access_mode = mode;
            config
                .validate()
                .map_err(|error| format!("配置校验失败：{error}"))?;
            self.inner
                .config_store
                .save(&config)
                .map_err(|error| format!("保存 config.toml 失败：{error}"))?;
            *lock(&self.inner.config) = config;
        }
        *self
            .inner
            .access_mode
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = mode;
        if mode.is_full_access() {
            self.inner.approve_all_pending();
        }
        self.inner.emit_snapshot();
        Ok(())
    }

    /// Current runtime access mode shared with the builtin policy.
    pub fn access_mode(&self) -> AccessMode {
        self.inner.access_mode()
    }

    // ---- queue management -------------------------------------------------

    pub fn edit_queued(
        &self,
        session_id: &str,
        item_id: &str,
        content: String,
    ) -> Result<(), String> {
        let text = content.trim();
        if text.is_empty() {
            return Err("排队消息内容不能为空".to_string());
        }
        self.inner
            .coordinator
            .edit_queued_message(session_id, item_id, text)
            .map_err(|error| format!("编辑排队消息失败：{error}"))?;
        self.inner
            .store
            .update_queued_message_content(item_id, text)
            .map_err(|error| format!("保存排队消息失败：{error}"))?;
        self.inner.emit_snapshot();
        Ok(())
    }

    pub fn delete_queued(&self, session_id: &str, item_id: &str) -> Result<(), String> {
        self.inner
            .coordinator
            .delete_queued_message(session_id, item_id)
            .map_err(|error| format!("删除排队消息失败：{error}"))?;
        self.inner
            .store
            .delete_queued_message(item_id)
            .map_err(|error| format!("删除排队消息失败：{error}"))?;
        self.inner.emit_snapshot();
        Ok(())
    }

    pub fn pause_queue(&self, session_id: &str) -> Result<(), String> {
        self.inner
            .coordinator
            .pause_queue(session_id)
            .map_err(|error| format!("暂停队列失败：{error}"))?;
        self.inner
            .store
            .set_queue_paused(session_id, true)
            .map_err(|error| format!("保存队列状态失败：{error}"))?;
        self.inner.emit_snapshot();
        Ok(())
    }

    /// Resume the session queue and automatically dispatch the head item.
    pub fn resume_queue(&self, session_id: &str) -> Result<(), String> {
        self.inner.workspace_paths_for_session(session_id)?;
        self.inner
            .coordinator
            .resume_queue(session_id)
            .map_err(|error| format!("恢复队列失败：{error}"))?;
        self.inner
            .store
            .set_queue_paused(session_id, false)
            .map_err(|error| format!("保存队列状态失败：{error}"))?;
        let dispatched = self.inner.dispatch_next(session_id)?;
        if !dispatched {
            self.inner.emit_snapshot();
        }
        Ok(())
    }

    /// Retry the most recent user message in this session without duplicating
    /// it in the transcript.
    pub fn retry_last(&self, session_id: &str) -> Result<(), String> {
        if self.inner.coordinator.session(session_id).is_none() {
            return Err(format!("会话不存在：{session_id}"));
        }
        if self
            .inner
            .coordinator
            .active_run(session_id)
            .map_err(|error| error.to_string())?
            .is_some()
        {
            return Err("当前会话仍在运行，请先停止或等待完成".to_string());
        }
        let config = self.config();
        if !config.is_model_configured() {
            return Err("模型尚未配置，请先在设置中完成配置".to_string());
        }
        let api_key = self
            .inner
            .model_api_key(&config)
            .ok_or_else(|| "尚未保存 API Key，请先在模型设置中填写".to_string())?;
        let messages = self
            .inner
            .store
            .list_messages(session_id)
            .map_err(|error| format!("读取历史失败：{error}"))?;
        let Some(index) = messages.iter().rposition(|message| {
            message.role == MessageRole::User
                && (!message.content.trim().is_empty() || !message.attachments.is_empty())
        }) else {
            return Err("当前会话没有可重试的用户消息".to_string());
        };
        let prompt = messages[index].content.clone();
        let attachments = messages[index].attachments.clone();
        if let Some(message) = self.inner.vision_unsupported_message(&config, &attachments) {
            return Err(message);
        }
        let history = messages[..index].to_vec();
        validate_references(
            &self.inner.workspace_paths_for_session(session_id)?,
            &attachments,
        )
        .map_err(|error| error.to_string())?;
        let run = self
            .inner
            .coordinator
            .start_run(session_id)
            .map_err(|error| format!("启动重试失败：{error}"))?;
        self.inner.start_agent_run(
            &config,
            &api_key,
            session_id,
            run,
            prompt,
            attachments,
            history,
        )?;
        self.inner.emit_snapshot();
        Ok(())
    }

    /// Regenerate an assistant answer in place.
    ///
    /// Validation happens before any destructive work: an unconfigured model,
    /// missing API key, or an active run in the session rejects the request
    /// without touching durable history. On success the target answer and every
    /// later message are truncated atomically, residual failure/approval state
    /// is cleared, and a fresh streaming run starts from the preceding user
    /// prompt with the remaining prior history. The new assistant reply is the
    /// only row written to SQLite; the user prompt is never duplicated.
    pub fn regenerate_message(
        &self,
        session_id: &str,
        assistant_message_id: &str,
    ) -> Result<String, String> {
        let _lifecycle = lock(&self.inner.lifecycle_lock);
        let config = self.config();
        let active_model = config
            .resolved_active_model()
            .ok_or_else(|| "模型尚未配置：请先完成模型设置后再重做".to_string())?;
        let api_key = self
            .inner
            .model_api_key(&config)
            .ok_or_else(|| "尚未保存 API Key：请先在模型设置中填写".to_string())?;
        if let Err(error) = ProviderConfig::new(
            active_model.endpoint.trim(),
            active_model.model_name.trim(),
            &api_key,
        ) {
            return Err(format!("模型配置无效：{error}"));
        }

        if self.inner.coordinator.session(session_id).is_none() {
            match self.inner.store.get_session(session_id) {
                Ok(Some(session)) => self.inner.coordinator.register_session(session),
                Ok(None) => return Err(format!("会话不存在：{session_id}")),
                Err(error) => return Err(format!("读取会话失败：{error}")),
            }
        }

        let coordinator_active = self
            .inner
            .coordinator
            .active_run(session_id)
            .map_err(|error| format!("读取运行状态失败：{error}"))?
            .is_some();
        if coordinator_active {
            return Err("当前会话正在生成，请先停止后再重做".to_string());
        }
        let workspace = self.inner.workspace_paths_for_session(session_id)?;

        let existing_messages = self
            .inner
            .store
            .list_messages(session_id)
            .map_err(|error| format!("重做失败：{error}"))?;
        let regenerated_attachments = existing_messages
            .iter()
            .position(|message| message.id == assistant_message_id)
            .and_then(|index| {
                existing_messages[..index]
                    .iter()
                    .rposition(|message| message.role == MessageRole::User)
                    .map(|user_index| existing_messages[user_index].attachments.clone())
            })
            .unwrap_or_default();
        if let Some(message) = self
            .inner
            .vision_unsupported_message(&config, &regenerated_attachments)
        {
            return Err(message);
        }

        validate_references(&workspace, &regenerated_attachments)
            .map_err(|error| error.to_string())?;
        let runs_before: Vec<String> = self
            .inner
            .store
            .list_runs(session_id)
            .map(|runs| runs.into_iter().map(|run| run.id).collect())
            .unwrap_or_default();
        let truncated = self
            .inner
            .store
            .truncate_for_regenerate(session_id, assistant_message_id)
            .map_err(|error| format!("重做失败：{error}"))?;
        if let Ok(after_runs) = self.inner.store.list_runs(session_id) {
            let after: BTreeSet<String> = after_runs.into_iter().map(|run| run.id).collect();
            let removed: Vec<String> = runs_before
                .into_iter()
                .filter(|run_id| !after.contains(run_id))
                .collect();
            if !removed.is_empty() {
                let _ = self.inner.coordinator.discard_runs(session_id, &removed);
            }
        }
        self.inner.clear_pending_for_session(session_id);

        let target_user_id = truncated.target_user_message.id.clone();
        let history_end = truncated
            .remaining_messages
            .iter()
            .rposition(|message| message.id == target_user_id)
            .ok_or_else(|| "重做失败：无法定位目标用户消息".to_string())?;
        let history = truncated.remaining_messages[..history_end].to_vec();
        let prompt = truncated.target_user_message.content.clone();
        let attachments = truncated.target_user_message.attachments.clone();

        let run = self
            .inner
            .coordinator
            .start_run(session_id)
            .map_err(|error| format!("启动重做失败：{error}"))?;
        let run_id = run.id.clone();
        match self.inner.start_agent_run(
            &config,
            &api_key,
            session_id,
            run,
            prompt,
            attachments,
            history,
        ) {
            Ok(()) => {
                self.inner.emit_snapshot();
                Ok(run_id)
            }
            Err(error) => {
                self.inner.emit_snapshot();
                Err(error)
            }
        }
    }

    /// Revise a user message in place and resend it from the prior history.
    ///
    /// All non-destructive checks (model/API key, session, active run,
    /// workspace, attachment reconciliation, vision and reference validity)
    /// run before SQLite is mutated. On success the target user message is
    /// updated atomically, every later message and run is truncated, and a new
    /// streaming run starts with the revised prompt.
    pub fn edit_user_message(
        &self,
        session_id: &str,
        user_message_id: &str,
        new_content: String,
        updated_references: Option<HashMap<String, ImageReference>>,
    ) -> Result<String, String> {
        let _lifecycle = lock(&self.inner.lifecycle_lock);
        let config = self.config();
        let active_model = config
            .resolved_active_model()
            .ok_or_else(|| "模型尚未配置：请先完成模型设置后再修订提问".to_string())?;
        let api_key = self
            .inner
            .model_api_key(&config)
            .ok_or_else(|| "尚未保存 API Key：请先在模型设置中填写".to_string())?;
        if let Err(error) = ProviderConfig::new(
            active_model.endpoint.trim(),
            active_model.model_name.trim(),
            &api_key,
        ) {
            return Err(format!("模型配置无效：{error}"));
        }

        if self.inner.coordinator.session(session_id).is_none() {
            match self.inner.store.get_session(session_id) {
                Ok(Some(session)) => self.inner.coordinator.register_session(session),
                Ok(None) => return Err(format!("会话不存在：{session_id}")),
                Err(error) => return Err(format!("读取会话失败：{error}")),
            }
        }

        let coordinator_active = self
            .inner
            .coordinator
            .active_run(session_id)
            .map_err(|error| format!("读取运行状态失败：{error}"))?
            .is_some();
        if coordinator_active {
            return Err("当前会话正在生成，请先停止后再修订".to_string());
        }
        let workspace = self.inner.workspace_paths_for_session(session_id)?;

        let existing_messages = self
            .inner
            .store
            .list_messages(session_id)
            .map_err(|error| format!("修订失败：{error}"))?;
        let target = existing_messages
            .iter()
            .find(|message| message.id == user_message_id)
            .ok_or_else(|| format!("未找到要修订的提问：{user_message_id}"))?;
        if target.role != MessageRole::User {
            return Err("只能修订用户提问".to_string());
        }

        let valid_span =
            |span: ImageReference, content: &str, label: &str| -> Option<ImageReference> {
                (span.start < span.end
                    && span.end <= content.len()
                    && content.is_char_boundary(span.start)
                    && content.is_char_boundary(span.end)
                    && content.get(span.start..span.end) == Some(label))
                .then_some(span)
            };

        let mut reconciled_attachments = Vec::new();
        for mut attachment in target.attachments.clone() {
            let label = attachment.label();
            match &attachment.source {
                Some(metis_core::FileSource::Workspace { .. }) => {
                    let found = match &updated_references {
                        Some(refs) => refs
                            .get(&attachment.id)
                            .and_then(|span| valid_span(*span, &new_content, &label)),
                        None => new_content.find(&label).map(|start| ImageReference {
                            start,
                            end: start + label.len(),
                        }),
                    };
                    if let Some(span) = found {
                        attachment.reference = Some(span);
                        reconciled_attachments.push(attachment);
                    }
                }
                _ => {
                    let from_map = updated_references
                        .as_ref()
                        .and_then(|refs| refs.get(&attachment.id))
                        .and_then(|span| valid_span(*span, &new_content, &label));
                    if let Some(span) = from_map {
                        attachment.reference = Some(span);
                    } else if let Some(existing) = attachment
                        .reference
                        .and_then(|span| valid_span(span, &new_content, &label))
                    {
                        attachment.reference = Some(existing);
                    } else {
                        attachment.reference = None;
                    }
                    reconciled_attachments.push(attachment);
                }
            }
        }

        let (content, attachments) = normalize_submission(new_content, reconciled_attachments)
            .map_err(|error| error.to_string())?;
        if content.trim().is_empty() && attachments.is_empty() {
            return Err("请输入修订后的提示词".to_string());
        }
        if let Some(message) = self.inner.vision_unsupported_message(&config, &attachments) {
            return Err(message);
        }
        validate_references(&workspace, &attachments).map_err(|error| error.to_string())?;

        let runs_before: Vec<String> = self
            .inner
            .store
            .list_runs(session_id)
            .map(|runs| runs.into_iter().map(|run| run.id).collect())
            .unwrap_or_default();
        let truncated = self
            .inner
            .store
            .edit_user_message_and_truncate(session_id, user_message_id, &content, &attachments)
            .map_err(|error| format!("修订失败：{error}"))?;
        if let Ok(after_runs) = self.inner.store.list_runs(session_id) {
            let after: BTreeSet<String> = after_runs.into_iter().map(|run| run.id).collect();
            let removed: Vec<String> = runs_before
                .into_iter()
                .filter(|run_id| !after.contains(run_id))
                .collect();
            if !removed.is_empty() {
                let _ = self.inner.coordinator.discard_runs(session_id, &removed);
            }
        }
        self.inner.clear_pending_for_session(session_id);

        let target_user_id = truncated.target_user_message.id.clone();
        let history_end = truncated
            .remaining_messages
            .iter()
            .rposition(|message| message.id == target_user_id)
            .ok_or_else(|| "修订失败：无法定位目标用户消息".to_string())?;
        let history = truncated.remaining_messages[..history_end].to_vec();

        if !truncated.remaining_messages[..history_end]
            .iter()
            .any(|message| message.role == MessageRole::User)
            && let Some(session) = self
                .inner
                .store
                .get_session(session_id)
                .map_err(|error| format!("读取会话失败：{error}"))?
        {
            let previous_derived = derive_title(&truncated.previous_content);
            if session.title == previous_derived || session.title == DEFAULT_SESSION_TITLE {
                let new_title = derive_title(&content);
                self.inner
                    .store
                    .update_session_title(session_id, &new_title)
                    .map_err(|error| format!("更新会话标题失败：{error}"))?;
                self.inner
                    .coordinator
                    .set_session_title(session_id, new_title);
            }
        }

        let run = self
            .inner
            .coordinator
            .start_run(session_id)
            .map_err(|error| format!("启动修订重发失败：{error}"))?;
        let run_id = run.id.clone();
        match self.inner.start_agent_run(
            &config,
            &api_key,
            session_id,
            run,
            content,
            attachments,
            history,
        ) {
            Ok(()) => {
                self.inner.emit_snapshot();
                Ok(run_id)
            }
            Err(error) => {
                self.inner.emit_snapshot();
                Err(error)
            }
        }
    }

    // ---- translation ------------------------------------------------------

    pub fn start_translation(&self, text: String) -> Result<(), String> {
        let source = text.trim().to_string();
        if source.is_empty() {
            return Err("请输入要翻译的文本".to_string());
        }
        let config = self.config();
        if !config.is_model_configured() {
            return Err("模型尚未配置：请先完成模型设置后再翻译".to_string());
        }
        let api_key = self
            .inner
            .model_api_key(&config)
            .ok_or_else(|| "尚未保存 API Key：请先在模型设置中填写".to_string())?;

        // Cancel any previous translation before starting a new one.
        self.inner.cancel_translation();
        let id = self.inner.translation_id.fetch_add(1, Ordering::SeqCst) + 1;
        let adapter = self.inner.build_translation_adapter(&config, &api_key)?;
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let cancel_notify = Arc::new(Notify::new());
        {
            let mut runtime = lock(&self.inner.runtime);
            runtime.translation = Some(ActiveTranslation {
                id,
                adapter: adapter.clone(),
                cancel_flag: cancel_flag.clone(),
                cancel_notify: cancel_notify.clone(),
            });
        }
        self.inner
            .emit(BackendEvent::Translation(TranslationEvent::Started { id }));
        let inner = self.inner.clone();
        self.inner.handle.spawn(async move {
            let (tx, mut rx) = unbounded_channel::<AppEvent>();
            let request =
                RunRequest::new("translation-ephemeral", format!("translate-{id}"), source);
            let adapter_for_run = adapter.clone();
            let run_fut = async move { adapter_for_run.run_turn(request, tx).await };
            tokio::pin!(run_fut);
            let mut outcome: Option<Result<RunOutcome, AdapterError>> = None;
            let mut translated = String::new();
            let mut cancelled = false;
            loop {
                if cancel_flag.load(Ordering::SeqCst) {
                    cancelled = true;
                    break;
                }
                tokio::select! {
                    biased;
                    _ = cancel_notify.notified() => {
                        cancelled = true;
                        break;
                    }
                    result = &mut run_fut, if outcome.is_none() => {
                        outcome = Some(result);
                        while let Ok(event) = rx.try_recv() {
                            if let AppEventKind::TextDelta { delta } = event.kind {
                                translated.push_str(&delta);
                                inner.emit(BackendEvent::Translation(TranslationEvent::Delta {
                                    id,
                                    delta,
                                }));
                            }
                        }
                        break;
                    }
                    event = rx.recv() => {
                        if let Some(event) = event
                            && let AppEventKind::TextDelta { delta } = event.kind
                        {
                            translated.push_str(&delta);
                            inner.emit(BackendEvent::Translation(TranslationEvent::Delta {
                                id,
                                delta,
                            }));
                        }
                    }
                }
            }
            // Clear the active translation slot if it is still us.
            {
                let mut runtime = lock(&inner.runtime);
                if runtime
                    .translation
                    .as_ref()
                    .is_some_and(|active| active.id == id)
                {
                    runtime.translation = None;
                }
            }
            if cancelled || cancel_flag.load(Ordering::SeqCst) {
                inner.emit(BackendEvent::Translation(TranslationEvent::Finished {
                    id,
                    ok: false,
                    cancelled: true,
                    message: Some("翻译已取消".to_string()),
                    translated,
                }));
                return;
            }
            match outcome {
                Some(Ok(result)) => {
                    if result.status == RunStatus::Succeeded
                        && result
                            .message
                            .as_deref()
                            .is_some_and(|text| !text.trim().is_empty())
                    {
                        let final_text = result.message.unwrap_or(translated);
                        inner.emit(BackendEvent::Translation(TranslationEvent::Finished {
                            id,
                            ok: true,
                            cancelled: false,
                            message: None,
                            translated: final_text,
                        }));
                    } else {
                        inner.emit(BackendEvent::Translation(TranslationEvent::Finished {
                            id,
                            ok: false,
                            cancelled: result.status == RunStatus::Cancelled,
                            message: result.message.or_else(|| Some("翻译失败".to_string())),
                            translated,
                        }));
                    }
                }
                Some(Err(error)) => {
                    inner.emit(BackendEvent::Translation(TranslationEvent::Finished {
                        id,
                        ok: false,
                        cancelled: false,
                        message: Some(format!("翻译失败：{error}")),
                        translated,
                    }));
                }
                None => {
                    inner.emit(BackendEvent::Translation(TranslationEvent::Finished {
                        id,
                        ok: false,
                        cancelled: true,
                        message: Some("翻译已取消".to_string()),
                        translated,
                    }));
                }
            }
        });
        Ok(())
    }

    pub fn cancel_translation(&self) {
        self.inner.cancel_translation();
    }

    /// Explicit "加入当前对话": write the translation into the active main
    /// session's SQLite history. Nothing is written before this call.
    pub fn commit_translation(&self, source: String, translated: String) -> Result<String, String> {
        if translated.trim().is_empty() {
            return Err("没有可加入对话的译文".to_string());
        }
        let session = self
            .inner
            .ensure_active_session(&source)
            .map_err(|error| format!("准备当前会话失败：{error}"))?;
        let mut context = TranslationContext::new(source.trim());
        context.set_translated_text(translated.trim());
        let message = context
            .to_main_session_message(&session.id)
            .ok_or_else(|| "没有可加入对话的译文".to_string())?;
        self.inner
            .store
            .append_message(&message)
            .map_err(|error| format!("写入当前会话失败：{error}"))?;
        self.inner.emit_snapshot();
        Ok(session.id)
    }

    // ---- history clearing -------------------------------------------------

    pub fn clear_history(&self) -> Result<ClearSummary, String> {
        let _lifecycle = lock(&self.inner.lifecycle_lock);
        self.inner.cancel_all_runs();
        let summary = self
            .inner
            .store
            .clear_history()
            .map_err(|error| format!("清除本地历史失败：{error}"))?;
        self.inner.coordinator.reset();
        {
            let mut runtime = lock(&self.inner.runtime);
            runtime.active_runs.clear();
        }
        *lock(&self.inner.recovery) = RecoveryReport::default();
        self.inner.emit_snapshot();
        Ok(summary)
    }
}

// ---------------------------------------------------------------------------
// MCP test planning and shared helpers
// ---------------------------------------------------------------------------

fn mcp_degraded_reason_summary(
    server_name: &str,
    reason: &str,
    missing_whitelist: &[String],
) -> String {
    if missing_whitelist.is_empty() {
        // Empty-whitelist degradations are already compact; keep the original
        // explanation without listing any tools.
        reason.to_string()
    } else {
        format!(
            "白名单失效：服务 '{server_name}' 上有 {} 个白名单工具缺失（可能已改名或下线，请重新核对授权）",
            missing_whitelist.len()
        )
    }
}

fn report_to_mcp_test(
    request_id: u64,
    report: &metis_agent::ConnectionReport,
    elapsed: Duration,
    catalog: Vec<(String, String)>,
) -> McpTestReport {
    let state = match &report.status {
        McpStatus::Connected => McpStateView::Connected {
            tool_count: report.allowed_tools.len(),
            allowed_tools: report.allowed_tools.clone(),
            advertised_count: report.advertised_count,
            missing_whitelist: report.missing_whitelist.clone(),
        },
        McpStatus::Degraded { reason } => McpStateView::Degraded {
            reason: mcp_degraded_reason_summary(
                &report.server_name,
                reason,
                &report.missing_whitelist,
            ),
            allowed_tools: report.allowed_tools.clone(),
            missing_whitelist: report.missing_whitelist.clone(),
        },
        McpStatus::Disconnected => McpStateView::Disconnected,
    };
    // Any ConnectionReport status other than Disconnected means the transport
    // itself is reachable and `catalog` holds the latest full `tools/list`
    // directory. Settings needs that catalog even when the whitelist is empty
    // or partially stale, so report transport success and let `state` carry
    // the degraded/empty-whitelist nuance.
    let ok = !matches!(report.status, McpStatus::Disconnected);
    let message = match &report.status {
        McpStatus::Connected => format!(
            "已连接 {}，可用工具 {} 个",
            report.server_name,
            report.allowed_tools.len()
        ),
        McpStatus::Degraded { .. } if report.missing_whitelist.is_empty() => format!(
            "已连接 {}，尚未授权工具（发现 {} 个）",
            report.server_name, report.advertised_count
        ),
        McpStatus::Degraded { .. } => format!(
            "已连接 {}，可用工具 {} 个，{} 个白名单工具缺失",
            report.server_name,
            report.allowed_tools.len(),
            report.missing_whitelist.len()
        ),
        McpStatus::Disconnected => format!("连接 {} 失败", report.server_name),
    };
    McpTestReport {
        request_id,
        ok,
        server_name: report.server_name.clone(),
        elapsed_ms: duration_ms(elapsed),
        state,
        message,
        catalog,
    }
}

/// Trim a server name; an empty field keeps the legacy `magpie` default.
fn normalize_mcp_server_name(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        DEFAULT_MCP_SERVER_NAME.to_string()
    } else {
        trimmed.to_string()
    }
}

/// Reject names that could collide with builtin tools, the `server__tool`
/// display separator, credential targets or path-like targets.
fn validate_mcp_server_name(name: &str) -> Result<(), String> {
    core_validate_mcp_server_name(name)
}

fn validate_mcp_config_names(servers: &[McpServerConfig]) -> Result<(), String> {
    let mut seen = std::collections::HashSet::new();
    for server in servers {
        let name = server.name.trim();
        validate_mcp_server_name(name)?;
        if !seen.insert(name.to_ascii_lowercase()) {
            return Err(format!("MCP 服务器名重复（不区分大小写）：{name}"));
        }
    }
    Ok(())
}

fn mcp_server_index(servers: &[McpServerConfig], name: &str) -> Option<usize> {
    let target = name.trim();
    if target.is_empty() {
        return None;
    }
    servers
        .iter()
        .position(|server| server.name.trim().eq_ignore_ascii_case(target))
}

fn mcp_credential_ref_in_use(config: &AppConfig, reference: &str) -> bool {
    config.mcp_servers.iter().any(|server| {
        server.credential_ref.as_deref() == Some(reference)
            || server.env_refs.values().any(|value| value == reference)
    })
}

fn mcp_credential_ref_in_use_except(
    config: &AppConfig,
    reference: &str,
    skip_index: Option<usize>,
) -> bool {
    config
        .mcp_servers
        .iter()
        .enumerate()
        .any(|(index, server)| {
            Some(index) != skip_index
                && (server.credential_ref.as_deref() == Some(reference)
                    || server.env_refs.values().any(|value| value == reference))
        })
}

fn allocate_mcp_env_credential_ref(
    config: &AppConfig,
    name: &str,
    env_key: &str,
    skip_index: Option<usize>,
    reserved: &BTreeSet<String>,
) -> String {
    let base = mcp_env_credential_ref(name, env_key);
    let free = |candidate: &str| {
        !reserved.contains(candidate)
            && !mcp_credential_ref_in_use_except(config, candidate, skip_index)
    };
    if free(&base) {
        return base;
    }
    for suffix in 2u32..=1000 {
        let candidate = format!("{base}-{suffix}");
        if free(&candidate) {
            return candidate;
        }
    }
    format!("{base}-{}", Uuid::new_v4().simple())
}

fn validate_stdio_command_cwd(command: Option<&str>, cwd: Option<&str>) -> Result<(), String> {
    let command = command.map(str::trim).unwrap_or_default();
    if command.is_empty() {
        return Err("请填写本地程序（command），例如 npx、uvx、python 或 exe 完整路径".to_string());
    }
    if command.chars().any(char::is_control) {
        return Err("本地程序 command 不能包含换行或控制字符".to_string());
    }
    if let Some(cwd) = cwd.map(str::trim).filter(|value| !value.is_empty())
        && (cwd.chars().any(char::is_control) || !Path::new(cwd).is_absolute())
    {
        return Err(format!("工作目录（cwd）需为无控制字符的绝对路径：{cwd}"));
    }
    Ok(())
}

/// Single unified builder for live runtime, startup recovery, reconnect and
/// isolated draft tests. Both HTTP and stdio go through here.
fn build_agent_mcp_config(
    name: &str,
    server: &McpServerConfig,
    env_values: &[(String, String)],
    bearer_token: Option<&str>,
) -> AgentMcpServerConfig {
    let mut config = match server.transport_kind() {
        McpTransportKind::Http => {
            let mut config = AgentMcpServerConfig::http(
                name,
                server.endpoint.as_deref().unwrap_or_default().trim(),
            );
            if let Some(token) = bearer_token.filter(|value| !value.trim().is_empty()) {
                config = config.with_bearer_token(token.trim());
            }
            config
        }
        McpTransportKind::Stdio => {
            let mut config = AgentMcpServerConfig::stdio(
                name,
                server.command.as_deref().unwrap_or(""),
                server.args.clone(),
            );
            for (key, value) in env_values {
                config = config.with_env(key.clone(), value.clone());
            }
            if let Some(cwd) = server
                .cwd
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                config = config.with_cwd(cwd);
            }
            config
        }
    };
    config = config.with_call_timeout(MCP_CONNECT_TIMEOUT);
    config
}

fn old_ref_for_migration(reference: &Option<String>) -> Option<&str> {
    reference
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn is_mcp_credential_target(reference: &str) -> bool {
    reference.trim().starts_with("metis/mcp/")
}

/// Pick a credential target for a newly typed token without overwriting a ref
/// shared with another configured server. The canonical name is preferred;
/// suffix targets are used only on collision.
fn allocate_mcp_credential_ref(
    config: &AppConfig,
    name: &str,
    skip_index: Option<usize>,
) -> String {
    let base = mcp_credential_ref(name);
    if !mcp_credential_ref_in_use_except(config, &base, skip_index) {
        return base;
    }
    for suffix in 2u32..=1000 {
        let candidate = format!("{base}-{suffix}");
        if !mcp_credential_ref_in_use_except(config, &candidate, skip_index) {
            return candidate;
        }
    }
    format!("{base}-{}", Uuid::new_v4().simple())
}

fn mcp_server_config_key(server: &McpServerConfig) -> String {
    server.name.trim().to_ascii_lowercase()
}

/// Errors for existing config entries that must never be connected or
/// authorized: case-insensitive duplicate names, reserved/dangerous names and
/// invalid MCP endpoints. Ordinary non-conflicting servers remain runnable.
fn mcp_config_issue_map(servers: &[McpServerConfig]) -> HashMap<String, String> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    for server in servers {
        *counts.entry(mcp_server_config_key(server)).or_default() += 1;
    }
    let mut issues = HashMap::new();
    for server in servers {
        let name = server.name.trim();
        let key = mcp_server_config_key(server);
        if let Err(message) = validate_mcp_server_name(name) {
            issues
                .entry(key)
                .or_insert_with(|| format!("MCP 服务配置无效，已拒绝执行：{message}"));
            continue;
        }
        if counts.get(&key).copied().unwrap_or(0) > 1 {
            issues.entry(key).or_insert_with(|| {
                format!("MCP 服务名冲突（不区分大小写重复）：{name}，已拒绝执行")
            });
            continue;
        }
        if server.enabled {
            match server.transport_kind() {
                McpTransportKind::Http => {
                    // Legacy HTTP entries (`transport: None`) ignore leftover
                    // `command` text: endpoint decides and command is never run.
                    let endpoint = server
                        .endpoint
                        .as_deref()
                        .map(str::trim)
                        .unwrap_or_default();
                    if endpoint.is_empty() {
                        continue;
                    }
                    if let Err(message) = validate_mcp_endpoint(endpoint, "MCP Endpoint URL") {
                        issues.entry(key).or_insert(message);
                    }
                }
                McpTransportKind::Stdio => {
                    if let Err(message) =
                        validate_stdio_command_cwd(server.command.as_deref(), server.cwd.as_deref())
                    {
                        issues.entry(key).or_insert(message);
                        continue;
                    }
                    if server.args.iter().any(|arg| arg.contains('\0')) {
                        issues
                            .entry(key)
                            .or_insert_with(|| "参数 args 不能包含 NUL 字符".to_string());
                    }
                }
            }
        }
    }
    issues
}

fn fnv1a_update(mut hash: u64, bytes: &[u8]) -> u64 {
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Fingerprint of everything that requires reconnecting a server: exact name,
/// endpoint, enabled flag, tool list and resolved token. Used only for
/// change detection so unrelated servers are never restarted.
fn mcp_server_signature(
    server: &McpServerConfig,
    token: Option<&str>,
    env_values: &[(String, String)],
) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    hash = fnv1a_update(hash, server.name.trim().as_bytes());
    hash = fnv1a_update(hash, &[0]);
    hash = fnv1a_update(
        hash,
        &[match server.transport_kind() {
            McpTransportKind::Http => 1,
            McpTransportKind::Stdio => 2,
        }],
    );
    hash = fnv1a_update(
        hash,
        server
            .endpoint
            .as_deref()
            .unwrap_or_default()
            .trim()
            .as_bytes(),
    );
    hash = fnv1a_update(hash, &[0, u8::from(server.enabled)]);
    for tool in &server.allowed_tools {
        hash = fnv1a_update(hash, tool.trim().as_bytes());
        hash = fnv1a_update(hash, &[0]);
    }
    hash = fnv1a_update(hash, &[0xff]);
    hash = fnv1a_update(hash, token.unwrap_or_default().as_bytes());
    hash = fnv1a_update(
        hash,
        mcp_execution_fingerprint(server, env_values).as_bytes(),
    );
    hash
}

fn mcp_tool_name_is_web_search(tool: &str) -> bool {
    // External tools may arrive already qualified as `server__tool`; only the
    // tool segment after the last `__` identifies the tool itself.
    let raw = tool.rsplit("__").next().unwrap_or(tool).trim();
    let normalized = raw.to_ascii_lowercase().replace('-', "_");
    matches!(
        normalized.as_str(),
        "web_search"
            | "websearch"
            | "search_web"
            | "internet_search"
            | "google_search"
            | "bing_search"
            | "brave_search"
            | "tavily_search"
            | "exa_search"
    ) || normalized.ends_with("_web_search")
        || normalized.starts_with("web_search_")
}

fn mcp_state_has_search_tool(view: &McpStateView) -> bool {
    view.available_tools()
        .iter()
        .any(|tool| mcp_tool_name_is_web_search(tool))
}

fn elapsed_ms(started: Instant) -> u64 {
    duration_ms(started.elapsed())
}

fn duration_ms(duration: Duration) -> u64 {
    duration.as_millis().min(u128::from(u64::MAX)) as u64
}

// ---------------------------------------------------------------------------
// BackendInner implementation
// ---------------------------------------------------------------------------

impl BackendInner {
    fn invalidate_memory_skills(&self) {
        *lock(&self.memory_skills_cache) = None;
    }

    fn memory_skills(&self, dispatch: bool) -> Arc<CachedMemorySkills> {
        let disabled_skills = lock(&self.config).disabled_skills.clone();
        let mut cache = lock(&self.memory_skills_cache);
        if !dispatch && let Some(hit) = cache.as_ref().filter(|hit| hit.current(&disabled_skills)) {
            return Arc::clone(hit);
        }
        let paths = &self.paths;
        let shared = self.shared_skills_dir.as_deref();
        let catalog = SkillCatalog::discover_for_paths(paths, shared);
        let inputs = [
            paths.memory_index_path(),
            paths.memory_dir(),
            paths.memory_journal_dir(),
            paths.memory_history_path(),
            paths.soul_path(),
            paths.skills_dir(),
        ]
        .into_iter()
        .chain(self.shared_skills_dir.clone())
        .chain(catalog.skills.iter().map(|s| s.skill_file.clone()))
        .map(|path| {
            let stamp = CachedMemorySkills::stamp(&path);
            (path, stamp)
        })
        .collect();
        let view = memory_skills_view(paths, shared, &catalog, &disabled_skills);
        let fresh = Arc::new(CachedMemorySkills {
            built: Instant::now(),
            inputs,
            disabled_skills,
            catalog,
            view,
        });
        *cache = Some(Arc::clone(&fresh));
        fresh
    }

    fn workspace_view(&self, stored: Option<&Path>) -> WorkspaceView {
        let status = self.paths.workspace_status(stored);
        let available = status.available
            && self
                .paths
                .validate_workspace_root(&status.root, self.shared_skills_dir.as_deref())
                .is_ok();
        WorkspaceView {
            root: status.root,
            is_default: status.is_default,
            available,
        }
    }

    fn session_info(&self, session_id: &str) -> Result<SessionInfo, String> {
        if let Some(session) = self.coordinator.session(session_id) {
            return Ok(session);
        }
        self.store
            .get_session(session_id)
            .map_err(|error| format!("读取会话失败：{error}"))?
            .ok_or_else(|| format!("会话不存在：{session_id}"))
    }

    /// Workspace-scoped paths for a session whose root is currently usable.
    /// Revalidates the persisted root (including symlink resolution) on every
    /// run start/dispatch so a folder swapped for a protected path later is
    /// reported as unavailable instead of widening workspace privileges.
    fn workspace_paths_for_session(&self, session_id: &str) -> Result<AppPaths, String> {
        let session = self.session_info(session_id)?;
        let stored = session.workspace_root.as_deref();
        let status = self.paths.workspace_status(stored);
        if !status.available {
            return Err(workspace_unavailable_message(&status.root));
        }
        let validated = self
            .paths
            .validate_workspace_root(&status.root, self.shared_skills_dir.as_deref())
            .map_err(|error| {
                format!(
                    "工作区不可用：{}（{error}）。请打开输入框下方的工作区菜单重新定位原工作区。",
                    status.root.display()
                )
            })?;
        let mut paths = self.paths.with_workspace_root(stored);
        paths.workspace_dir = validated.path;
        Ok(paths)
    }

    fn create_default_session(&self) -> Result<String, String> {
        let session = self
            .store
            .create_session(DEFAULT_SESSION_TITLE)
            .map_err(|error| format!("创建会话失败：{error}"))?;
        self.coordinator.register_session(session.clone());
        self.store
            .switch_active_session(&session.id, None)
            .map_err(|error| format!("切换活跃会话失败：{error}"))?;
        self.coordinator
            .switch_session(&session.id)
            .map_err(|error| format!("切换活跃会话失败：{error}"))?;
        Ok(session.id)
    }

    fn emit(&self, event: BackendEvent) {
        let _ = self.event_tx.send(event);
    }

    fn emit_snapshot(&self) {
        let snapshot = self.snapshot();
        self.emit(BackendEvent::Snapshot(Box::new(snapshot)));
    }

    fn clear_pending_for_session(&self, session_id: &str) {
        let mut pending = lock(&self.pending_approvals);
        pending.retain(|(pending_session, _), _| pending_session != session_id);
    }

    fn clear_all_pending(&self) {
        lock(&self.pending_approvals).clear();
    }

    fn access_mode(&self) -> AccessMode {
        *self
            .access_mode
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn approve_all_pending(&self) {
        let drained: Vec<PendingApproval> = {
            let mut pending = lock(&self.pending_approvals);
            pending.drain().map(|(_, approval)| approval).collect()
        };
        for approval in drained {
            let _ = approval.decision.send(true);
        }
    }

    fn snapshot(&self) -> StateSnapshot {
        let config = lock(&self.config).clone();
        let recovery = lock(&self.recovery).clone();
        let model = self.model_view(&config);
        let mcp_servers = self.mcp_views(&config);
        let mcp = mcp_servers
            .first()
            .cloned()
            .unwrap_or_else(default_mcp_view);
        let active_session_id = self.coordinator.active_session_id();
        let (mut sessions, messages, runs) = self.snapshot_history(active_session_id.as_deref());
        self.overlay_queue_lengths(&mut sessions);
        let current = active_session_id
            .as_deref()
            .and_then(|session_id| self.build_session_view(session_id, messages, runs));
        let workspace = current
            .as_ref()
            .map(|view| view.workspace.clone())
            .unwrap_or_else(|| self.workspace_view(None));
        let memory_skills = self.memory_skills(false).view.clone();
        StateSnapshot {
            active_session_id,
            sessions,
            current,
            model,
            mcp,
            mcp_servers,
            hotkey: HotkeyView {
                primary: config.hotkey.primary,
                alternatives: config.hotkey.alternatives,
            },
            access_mode: self.access_mode(),
            workspace,
            recovery,
            memory_skills,
        }
    }

    fn overlay_queue_lengths(&self, sessions: &mut [SessionSummary]) {
        if sessions.is_empty() {
            return;
        }
        let lengths = self.coordinator.nonempty_queue_lengths();
        for summary in sessions {
            summary.queue_len = lengths.get(&summary.id).copied().unwrap_or_default();
        }
    }

    fn snapshot_history(
        &self,
        active: Option<&str>,
    ) -> (Vec<SessionSummary>, Vec<ChatMessage>, Vec<RunState>) {
        // Serialize consumption and refresh, but release this mutex before
        // taking any coordinator, runtime or streaming-buffer locks.
        let mut cache = lock(&self.history);
        let changes = self.store.take_history_changes().unwrap_or_default();
        if changes.is_none() {
            *cache = SnapshotHistory::default();
        }
        let changes = changes.unwrap_or_default();
        if active != cache.session_id.as_deref() {
            cache.session_id = active.map(str::to_owned);
            cache.messages = None;
            cache.runs = None;
        }
        if let Some(change) = active.and_then(|id| changes.get(id)) {
            if change.messages {
                cache.messages = None;
            }
            if change.runs {
                cache.runs = None;
            }
        }
        if !changes.is_empty()
            && let Some(summaries) = cache.summaries.as_mut()
        {
            let ids: Vec<_> = changes.keys().cloned().collect();
            match self
                .store
                .history_hits(&ids)
                .map(|hits| self.persisted_summaries(hits))
            {
                Ok((changed, true)) => {
                    summaries.retain(|s| !changes.contains_key(&s.id));
                    summaries.extend(changed);
                    // Same order as the store (UTC timestamps, then ID).
                    summaries.sort_by(|a, b| {
                        b.updated_at
                            .cmp(&a.updated_at)
                            .then_with(|| b.id.cmp(&a.id))
                    });
                }
                _ => cache.summaries = None,
            }
        }
        let summaries = if let Some(summaries) = &cache.summaries {
            summaries.clone()
        } else {
            let (summaries, complete) = self
                .store
                .history_hits(&[])
                .map(|hits| self.persisted_summaries(hits))
                .unwrap_or_default();
            if complete {
                cache.summaries = Some(summaries.clone());
            }
            summaries
        };
        if let Some(id) = active {
            if cache.messages.is_none() {
                cache.messages = self.store.list_messages(id).ok();
            }
            if cache.runs.is_none() {
                cache.runs = self.store.list_runs(id).ok();
            }
        }
        (
            summaries,
            cache.messages.clone().unwrap_or_default(),
            cache.runs.clone().unwrap_or_default(),
        )
    }

    // A failed draft read must neither hide history nor cache missing flags.
    fn persisted_summaries(&self, hits: Vec<SessionSearchHit>) -> (Vec<SessionSummary>, bool) {
        let session_ids: Vec<String> = hits.iter().map(|hit| hit.session.id.clone()).collect();
        let drafts = self.store.draft_presence(&session_ids);
        let complete = drafts.is_ok();
        let mut draft_presence = drafts.unwrap_or_default();
        let summaries = hits
            .into_iter()
            .map(|hit| {
                let has_draft = draft_presence.remove(&hit.session.id).unwrap_or(false);
                let summary = hit
                    .snippet
                    .unwrap_or_default()
                    .trim()
                    .chars()
                    .take(80)
                    .map(|c| if c == '\n' { ' ' } else { c })
                    .collect::<String>();
                SessionSummary {
                    id: hit.session.id,
                    title: hit.session.title,
                    summary,
                    created_at: hit.session.created_at,
                    updated_at: hit.session.updated_at,
                    status: hit.latest_run_status,
                    queue_len: 0,
                    has_draft,
                }
            })
            .collect();
        (summaries, complete)
    }

    fn build_session_view(
        &self,
        session_id: &str,
        mut messages: Vec<ChatMessage>,
        runs: Vec<RunState>,
    ) -> Option<SessionView> {
        let session = self
            .store
            .get_session(session_id)
            .ok()
            .flatten()
            .or_else(|| self.coordinator.session(session_id))?;
        let stored_draft = self.store.get_draft(session_id).ok().flatten();
        let draft = stored_draft
            .as_ref()
            .map(|draft| draft.content.clone())
            .unwrap_or_default();
        let draft_attachments = stored_draft
            .as_ref()
            .map(|draft| draft.attachments.clone())
            .unwrap_or_default();
        let draft_next_number = stored_draft
            .as_ref()
            .map(|draft| draft.next_number)
            .unwrap_or(0);
        let queue = self
            .coordinator
            .queued_messages(session_id)
            .unwrap_or_default();
        let queue_paused = self
            .coordinator
            .queue_state(session_id)
            .map(|state| state == QueueState::Paused)
            .unwrap_or(false);
        let active_run = self.coordinator.active_run(session_id).ok().flatten();
        // Overlay live streaming buffer so snapshots stay authoritative.
        {
            let runtime = lock(&self.runtime);
            if let Some(active) = runtime.active_runs.get(session_id) {
                let buffer = lock(&active.buffer);
                if let Some(message) = messages
                    .iter_mut()
                    .find(|message| message.id == buffer.assistant_message_id)
                {
                    message.content = buffer.text.clone();
                    message.sources = buffer.sources.clone();
                }
            }
        }
        let latest_run = runs.last().cloned();
        let tool_calls = latest_run
            .as_ref()
            .map(|run| {
                self.store
                    .list_tool_calls_for_run(&run.id)
                    .unwrap_or_default()
            })
            .unwrap_or_default();
        let failure_step = latest_run.as_ref().and_then(|run| {
            if matches!(
                run.status,
                RunStatus::Failed | RunStatus::Cancelled | RunStatus::Unverified
            ) {
                Some(classify_failure(run, &tool_calls))
            } else {
                None
            }
        });
        let failure_reason = latest_run.as_ref().and_then(|run| {
            if matches!(
                run.status,
                RunStatus::Failed | RunStatus::Cancelled | RunStatus::Unverified
            ) {
                Some(
                    run.error_message
                        .clone()
                        .unwrap_or_else(|| match run.status {
                            RunStatus::Cancelled => "本轮已取消".to_string(),
                            RunStatus::Unverified => "本轮结果未验证".to_string(),
                            _ => "模型返回错误".to_string(),
                        }),
                )
            } else {
                None
            }
        });
        // Truncation is persisted as a trailing system notice while the run
        // itself succeeded; surface it as a failure banner too.
        let truncated_notice = messages.last().and_then(|message| {
            if message.role == MessageRole::System
                && (message.content.starts_with("本轮输出被截断")
                    || message.content.starts_with("本轮失败")
                    || message.content.starts_with("已取消本轮"))
            {
                Some(message.content.clone())
            } else {
                None
            }
        });
        let (failure_step, failure_reason) = if active_run.is_none() {
            match (failure_step, failure_reason) {
                (Some(step), Some(reason)) => (Some(step), Some(reason)),
                _ => match truncated_notice {
                    Some(notice) => {
                        let step = if notice.contains("（连接）") {
                            "连接".to_string()
                        } else if notice.contains("（工具）") {
                            "工具".to_string()
                        } else {
                            "模型".to_string()
                        };
                        (Some(step), Some(notice))
                    }
                    None => (None, None),
                },
            }
        } else {
            (None, None)
        };
        let has_user_message = messages
            .iter()
            .any(|message| message.role == MessageRole::User && !message.content.trim().is_empty());
        let retryable = failure_step.is_some() && has_user_message && active_run.is_none();
        let pending_approval = {
            let pending = lock(&self.pending_approvals);
            let mut matches: Vec<&PendingApproval> = pending
                .iter()
                .filter(|((pending_session, _), _)| pending_session == session_id)
                .map(|(_, approval)| approval)
                .collect();
            matches.sort_by(|a, b| a.view.tool_call_id.cmp(&b.view.tool_call_id));
            matches.first().map(|approval| approval.view.clone())
        };
        let message_count = messages.len();
        let estimated_chars: usize = messages
            .iter()
            .map(|message| message.content.chars().count())
            .sum();
        let estimated_tokens = estimated_chars.div_ceil(4);
        let last_turn_ms = latest_run
            .as_ref()
            .map(|run| (run.updated_at - run.created_at).num_milliseconds().max(0) as u64);
        let meter = ContextMeter {
            message_count,
            estimated_chars,
            estimated_tokens,
            last_turn_ms,
        };
        let workspace = self.workspace_view(session.workspace_root.as_deref());
        Some(SessionView {
            id: session.id,
            title: session.title,
            created_at: session.created_at,
            updated_at: session.updated_at,
            scroll_anchor: session.scroll_anchor,
            workspace,
            draft,
            draft_attachments,
            draft_next_number,
            messages,
            queue,
            queue_paused,
            active_run,
            latest_run,
            runs,
            tool_calls,
            failure_step,
            failure_reason,
            retryable,
            pending_approval,
            meter,
        })
    }

    fn model_view(&self, config: &AppConfig) -> ModelView {
        let active = config.resolved_active_model();
        let effective_providers = config.effective_model_providers();
        let is_legacy_only = config.model_providers.is_empty();
        let mut providers = Vec::with_capacity(effective_providers.len());
        let mut selectable = Vec::new();
        for provider in &effective_providers {
            let has_api_key = self.provider_api_key(provider, is_legacy_only).is_some();
            let display_name = provider.display_name();
            for model_name in &provider.models {
                let is_active = active.as_ref().is_some_and(|current| {
                    current.provider_id == provider.id && current.model_name == *model_name
                });
                selectable.push(SelectableModel {
                    provider_id: provider.id.clone(),
                    provider_name: display_name.clone(),
                    endpoint: provider.endpoint.clone(),
                    model_name: model_name.clone(),
                    has_api_key,
                    active: is_active,
                });
            }
            providers.push(ModelProviderView {
                id: provider.id.clone(),
                name: display_name,
                endpoint: provider.endpoint.clone(),
                credential_ref: provider.credential_ref.clone(),
                has_api_key,
                models: provider.models.clone(),
            });
        }
        if let Some(active) = active {
            ModelView {
                configured: true,
                active_provider_id: Some(active.provider_id),
                active_provider_name: active.provider_name,
                base_url: active.endpoint,
                model_name: active.model_name,
                credential_ref: active.credential_ref,
                has_api_key: self.model_api_key(config).is_some(),
                providers,
                selectable,
            }
        } else {
            ModelView {
                configured: false,
                active_provider_id: None,
                active_provider_name: String::new(),
                base_url: config.model.endpoint.clone(),
                model_name: config.model.model_name.clone(),
                credential_ref: config.model.credential_ref.clone(),
                has_api_key: self.model_api_key(config).is_some(),
                providers,
                selectable,
            }
        }
    }

    fn mcp_views(&self, config: &AppConfig) -> Vec<McpView> {
        let runtime = lock(&self.runtime);
        let issues = mcp_config_issue_map(&config.mcp_servers);
        config
            .mcp_servers
            .iter()
            .map(|server| {
                let issue = issues
                    .get(&mcp_server_config_key(server))
                    .map(String::as_str);
                self.mcp_view_for_server(server, &runtime, issue)
            })
            .collect()
    }

    fn mcp_view_for_server(
        &self,
        server: &McpServerConfig,
        runtime: &RuntimeState,
        issue: Option<&str>,
    ) -> McpView {
        let enabled = server.enabled;
        let kind = server.transport_kind();
        let trusted = match kind {
            McpTransportKind::Http => true,
            McpTransportKind::Stdio => self.is_stdio_trusted(server),
        };
        let status = if !enabled {
            McpStateView::Disconnected
        } else if let Some(reason) = issue {
            McpStateView::Degraded {
                reason: reason.to_string(),
                allowed_tools: Vec::new(),
                missing_whitelist: Vec::new(),
            }
        } else if kind == McpTransportKind::Stdio && !trusted {
            McpStateView::AwaitingTrust
        } else {
            runtime
                .mcp
                .servers
                .get(&mcp_server_config_key(server))
                .map(|entry| entry.view.clone())
                .unwrap_or(McpStateView::Disconnected)
        };
        let has_token = kind == McpTransportKind::Http
            && server
                .credential_ref
                .as_deref()
                .and_then(|reference| self.credentials.get(reference).ok().flatten())
                .is_some_and(|secret| !secret.trim().is_empty());
        let env = server
            .env_refs
            .iter()
            .map(|(key, reference)| McpEnvView {
                key: key.clone(),
                has_value: self
                    .credentials
                    .get(reference)
                    .ok()
                    .flatten()
                    .is_some_and(|value| !value.is_empty()),
            })
            .collect();
        McpView {
            configured: true,
            enabled,
            transport: kind,
            server_name: server.name.clone(),
            endpoint: server.endpoint.clone().unwrap_or_default(),
            command: server.command.clone().unwrap_or_default(),
            args: server.args.clone(),
            cwd: server.cwd.clone().unwrap_or_default(),
            env,
            trusted,
            has_token,
            allowed_tools: server.allowed_tools.clone(),
            status,
        }
    }

    fn rollback_credential_writes(&self, written: &[(String, Option<String>)]) {
        for (target, previous) in written.iter().rev() {
            self.restore_mcp_credential(target, previous.as_deref(), true);
        }
    }

    fn mcp_trusted_fingerprint(&self, name_lower: &str) -> Option<String> {
        lock(&self.mcp_trust).get(name_lower).cloned()
    }

    fn persist_mcp_trust_map(&self, map: &HashMap<String, String>) -> Result<(), String> {
        let json =
            serde_json::to_string(map).map_err(|error| format!("序列化信任记录失败：{error}"))?;
        self.store
            .set_app_state(MCP_TRUST_STORE_KEY, Some(&json))
            .map_err(|error| format!("保存本地命令信任记录失败：{error}"))?;
        *lock(&self.mcp_trust) = map.clone();
        Ok(())
    }

    fn record_mcp_trust(&self, name: &str, fingerprint: &str) -> Result<(), String> {
        let mut map = lock(&self.mcp_trust).clone();
        map.insert(name.trim().to_ascii_lowercase(), fingerprint.to_string());
        self.persist_mcp_trust_map(&map)
    }

    fn replace_mcp_trust_map(&self, map: HashMap<String, String>) {
        if let Err(error) = self.persist_mcp_trust_map(&map) {
            // Revocation is security-critical: update memory even if disk failed.
            tracing::warn!(%error, "failed to persist MCP trust map update");
            *lock(&self.mcp_trust) = map;
        }
    }

    fn remove_mcp_trust(&self, name: &str) {
        let mut map = lock(&self.mcp_trust).clone();
        if map.remove(&name.trim().to_ascii_lowercase()).is_some() {
            self.replace_mcp_trust_map(map);
        }
    }

    fn resolve_saved_stdio_env(
        &self,
        server: &McpServerConfig,
    ) -> Result<Vec<(String, String)>, String> {
        let mut values = Vec::with_capacity(server.env_refs.len());
        for (key, reference) in &server.env_refs {
            let value = self
                .credentials
                .get(reference)
                .map_err(|error| format!("读取环境变量 {key} 凭据失败：{error}"))?
                .filter(|value| !value.is_empty())
                .ok_or_else(|| {
                    format!("环境变量 {key} 的已保存凭据不存在或为空，请编辑服务重新填写值")
                })?;
            values.push((key.clone(), value));
        }
        Ok(values)
    }

    fn is_stdio_trusted(&self, server: &McpServerConfig) -> bool {
        if server.transport_kind() != McpTransportKind::Stdio {
            return true;
        }
        let Ok(env_values) = self.resolve_saved_stdio_env(server) else {
            return false;
        };
        let fingerprint = mcp_execution_fingerprint(server, &env_values);
        lock(&self.mcp_trust)
            .get(&mcp_server_config_key(server))
            .is_some_and(|stored| stored == &fingerprint)
    }

    /// Build the exact `McpServerConfig` that save/test/runtime will all use,
    /// together with resolved env plaintext (in memory only), bearer token,
    /// execution fingerprint and credential write/cleanup plans.
    fn stage_mcp_server(
        &self,
        original: Option<&str>,
        input: &McpSettingsInput,
        config: &AppConfig,
    ) -> Result<StagedMcpServer, String> {
        let original_index = match original {
            Some(original_name) => Some(
                mcp_server_index(&config.mcp_servers, original_name)
                    .ok_or_else(|| format!("找不到 MCP 服务：{}", original_name.trim()))?,
            ),
            None => None,
        };
        let old = original_index.and_then(|index| config.mcp_servers.get(index));
        let name = normalize_mcp_server_name(&input.server_name);
        validate_mcp_server_name(&name)?;
        if let Some(existing_index) = mcp_server_index(&config.mcp_servers, &name)
            && Some(existing_index) != original_index
        {
            return Err(format!("MCP 服务器名已存在：{name}"));
        }
        if input.args.len() > 256 {
            return Err("参数 args 数量过多（最多 256 个）".to_string());
        }
        let tools = parse_tool_list(&input.allowed_tools);
        let enabled = input.enabled;

        match input.transport {
            McpTransportKind::Http => {
                let endpoint_raw = input.endpoint.trim();
                if endpoint_raw.is_empty() {
                    if enabled {
                        return Err(
                            "请填写 MCP Endpoint URL（例如 http://127.0.0.1:8787/mcp）".to_string()
                        );
                    }
                } else {
                    validate_mcp_endpoint(endpoint_raw, "MCP Endpoint URL")?;
                }
                let endpoint = if endpoint_raw.is_empty() {
                    None
                } else {
                    Some(endpoint_raw.to_string())
                };
                let same_endpoint = old.is_some_and(|old| {
                    old.transport_kind() == McpTransportKind::Http
                        && old.endpoint.as_deref().map(str::trim)
                            == endpoint.as_deref().map(str::trim)
                });
                let old_credential_ref = old.and_then(|old| old.credential_ref.clone());
                let token_input = input.bearer_token.trim();
                let mut cleanup_candidates = Vec::new();
                let mut credential_writes = Vec::new();
                let (credential_ref, bearer_token) = if input.clear_token && token_input.is_empty()
                {
                    cleanup_candidates.extend(old_credential_ref.iter().cloned());
                    (None, None)
                } else if !token_input.is_empty() {
                    if token_input.len() > MAX_SECRET_BYTES {
                        return Err(format!("Bearer Token 超过 {MAX_SECRET_BYTES} 字节上限"));
                    }
                    let keep_old_ref = same_endpoint
                        && old_credential_ref.as_deref().is_some_and(|reference| {
                            is_mcp_credential_target(reference)
                                && !mcp_credential_ref_in_use_except(
                                    config,
                                    reference,
                                    original_index,
                                )
                        });
                    let target = if keep_old_ref {
                        old_credential_ref.clone().unwrap()
                    } else {
                        allocate_mcp_credential_ref(config, &name, original_index)
                    };
                    if old_credential_ref.as_deref() != Some(target.as_str()) {
                        cleanup_candidates.extend(old_credential_ref.iter().cloned());
                    }
                    credential_writes.push((target.clone(), token_input.to_string()));
                    (Some(target), Some(token_input.to_string()))
                } else if same_endpoint {
                    let mut target_ref = old_credential_ref.clone();
                    // Preserve canonical rename migration: an exclusively owned
                    // canonical ref moves to the new name's canonical target so
                    // the old target is cleaned up instead of leaking.
                    if let (Some(old), Some(old_ref)) =
                        (old.as_ref(), old_ref_for_migration(&old_credential_ref))
                    {
                        let old_name = old.name.trim();
                        let new_canonical = mcp_credential_ref(&name);
                        if old_name != name
                            && old_ref == mcp_credential_ref(old_name)
                            && is_mcp_credential_target(old_ref)
                            && !mcp_credential_ref_in_use_except(config, old_ref, original_index)
                            && !mcp_credential_ref_in_use_except(
                                config,
                                &new_canonical,
                                original_index,
                            )
                        {
                            let secret = self
                                .credentials
                                .get(old_ref)
                                .map_err(|error| format!("读取 MCP Token 失败：{error}"))?;
                            if let Some(secret) = secret.filter(|value| !value.trim().is_empty()) {
                                let value = secret.trim().to_string();
                                credential_writes.push((new_canonical.clone(), value.clone()));
                                cleanup_candidates.push(old_ref.to_string());
                                target_ref = Some(new_canonical);
                            }
                        }
                    }
                    let existing_token = target_ref
                        .as_deref()
                        .map(|reference| {
                            self.credentials
                                .get(reference)
                                .map_err(|error| format!("读取 MCP Token 失败：{error}"))
                        })
                        .transpose()?
                        .flatten();
                    (target_ref, existing_token)
                } else {
                    // Endpoint changed (or switching from stdio): never silently
                    // send the old endpoint's token to a new destination.
                    cleanup_candidates.extend(old_credential_ref.iter().cloned());
                    (None, None)
                };
                if let Some(old) = old.as_ref().filter(|old| !old.env_refs.is_empty()) {
                    cleanup_candidates.extend(old.env_refs.values().cloned());
                }
                cleanup_candidates.sort();
                cleanup_candidates.dedup();
                Ok(StagedMcpServer {
                    server: McpServerConfig {
                        name,
                        transport: Some(McpTransportKind::Http),
                        endpoint,
                        command: None,
                        args: Vec::new(),
                        cwd: None,
                        env_refs: BTreeMap::new(),
                        credential_ref,
                        allowed_tools: tools,
                        enabled,
                    },
                    env_values: Vec::new(),
                    bearer_token,
                    execution_fingerprint: None,
                    credential_writes,
                    cleanup_candidates,
                })
            }
            McpTransportKind::Stdio => {
                let command = input.command.trim();
                validate_stdio_command_cwd(Some(command), Some(input.cwd.trim()))?;
                if input.args.iter().any(|arg| arg.contains('\0')) {
                    return Err("参数 args 不能包含 NUL 字符".to_string());
                }
                let args = input.args.clone();
                let cwd = input.cwd.trim();
                let cwd = if cwd.is_empty() {
                    None
                } else {
                    Some(cwd.to_string())
                };

                let empty_env: BTreeMap<String, String> = BTreeMap::new();
                let old_env_refs = old.map(|old| &old.env_refs).unwrap_or(&empty_env);
                let mut env_refs = BTreeMap::new();
                let mut env_values = Vec::new();
                let mut credential_writes = Vec::new();
                let mut seen_upper = std::collections::HashSet::new();
                let mut reserved: BTreeSet<String> = BTreeSet::new();
                for row in &input.env {
                    let key = row.key.trim();
                    if key.is_empty() && row.value.is_empty() {
                        continue;
                    }
                    validate_env_var_name(key)?;
                    if !seen_upper.insert(key.to_ascii_uppercase()) {
                        return Err(format!("环境变量名重复（不区分大小写）：{key}"));
                    }
                    if row.value.is_empty() {
                        let existing_ref = old_env_refs.get(key).ok_or_else(|| {
                            format!(
                                "新增或改名的环境变量 {key} 必须填写值（仅同名变量留空表示保留已保存值）"
                            )
                        })?;
                        let value = self
                            .credentials
                            .get(existing_ref)
                            .map_err(|error| format!("读取环境变量 {key} 凭据失败：{error}"))?
                            .filter(|value| !value.is_empty())
                            .ok_or_else(|| {
                                format!("环境变量 {key} 的已保存凭据不存在，请重新填写值")
                            })?;
                        env_refs.insert(key.to_string(), existing_ref.clone());
                        reserved.insert(existing_ref.clone());
                        env_values.push((key.to_string(), value));
                    } else {
                        if row.value.len() > MAX_SECRET_BYTES {
                            return Err(format!(
                                "环境变量 {key} 的值超过 {MAX_SECRET_BYTES} 字节上限"
                            ));
                        }
                        let reuse_ref = old_env_refs.get(key).filter(|reference| {
                            is_mcp_credential_target(reference)
                                && !mcp_credential_ref_in_use_except(
                                    config,
                                    reference,
                                    original_index,
                                )
                                && !reserved.contains(*reference)
                        });
                        let target = match reuse_ref {
                            Some(reference) => reference.clone(),
                            None => allocate_mcp_env_credential_ref(
                                config,
                                &name,
                                key,
                                original_index,
                                &reserved,
                            ),
                        };
                        reserved.insert(target.clone());
                        credential_writes.push((target.clone(), row.value.clone()));
                        env_refs.insert(key.to_string(), target);
                        env_values.push((key.to_string(), row.value.clone()));
                    }
                }

                let mut cleanup_candidates: Vec<String> = old_env_refs.values().cloned().collect();
                if let Some(old) = old {
                    cleanup_candidates.extend(old.credential_ref.iter().cloned());
                }
                cleanup_candidates.sort();
                cleanup_candidates.dedup();

                let server = McpServerConfig {
                    name,
                    transport: Some(McpTransportKind::Stdio),
                    endpoint: None,
                    command: Some(command.to_string()),
                    args,
                    cwd,
                    env_refs,
                    credential_ref: None,
                    allowed_tools: tools,
                    enabled,
                };
                let execution_fingerprint = Some(mcp_execution_fingerprint(&server, &env_values));
                Ok(StagedMcpServer {
                    server,
                    env_values,
                    bearer_token: None,
                    execution_fingerprint,
                    credential_writes,
                    cleanup_candidates,
                })
            }
        }
    }

    fn restore_mcp_credential(&self, reference: &str, previous: Option<&str>, wrote: bool) {
        if !wrote {
            return;
        }
        match previous {
            Some(value) => {
                let _ = self.credentials.set(reference, value);
            }
            None => {
                let _ = self.credentials.delete(reference);
            }
        }
    }

    fn provider_api_key(
        &self,
        provider: &ModelProviderConfig,
        allow_legacy_fallback: bool,
    ) -> Option<String> {
        if let Some(reference) = provider
            .credential_ref
            .as_deref()
            .map(str::trim)
            .filter(|reference| !reference.is_empty())
            && let Some(secret) = self
                .credentials
                .get(reference)
                .ok()
                .flatten()
                .filter(|secret| !secret.trim().is_empty())
        {
            return Some(secret);
        }
        if allow_legacy_fallback && provider.id.eq_ignore_ascii_case("default") {
            return self
                .credentials
                .get(MODEL_CREDENTIAL_REF)
                .ok()
                .flatten()
                .filter(|secret| !secret.trim().is_empty());
        }
        None
    }

    fn provider_api_key_by_id(&self, config: &AppConfig, provider_id: &str) -> Option<String> {
        let is_legacy_only = config.model_providers.is_empty();
        config
            .effective_model_providers()
            .iter()
            .find(|provider| provider.id.eq_ignore_ascii_case(provider_id))
            .and_then(|provider| self.provider_api_key(provider, is_legacy_only))
    }

    fn model_api_key(&self, config: &AppConfig) -> Option<String> {
        if let Some(active) = config.resolved_active_model() {
            if let Some(reference) = active
                .credential_ref
                .as_deref()
                .map(str::trim)
                .filter(|reference| !reference.is_empty())
                && let Some(secret) = self
                    .credentials
                    .get(reference)
                    .ok()
                    .flatten()
                    .filter(|secret| !secret.trim().is_empty())
            {
                return Some(secret);
            }
            if config.model_providers.is_empty() && active.provider_id == "default" {
                return self
                    .credentials
                    .get(MODEL_CREDENTIAL_REF)
                    .ok()
                    .flatten()
                    .filter(|secret| !secret.trim().is_empty());
            }
            return None;
        }
        if config.model_providers.is_empty() {
            let reference = config
                .model
                .credential_ref
                .as_deref()
                .map(str::trim)
                .filter(|reference| !reference.is_empty())
                .unwrap_or(MODEL_CREDENTIAL_REF);
            return self
                .credentials
                .get(reference)
                .ok()
                .flatten()
                .filter(|secret| !secret.trim().is_empty());
        }
        None
    }

    // ---- MCP runtime ------------------------------------------------------

    /// Reconcile live MCP connections with the saved config. Only servers
    /// whose connection identity changed are disconnected/reconnected; all
    /// other servers keep their independent connection untouched.
    fn reconcile_mcp_runtime(self: &Arc<Self>, config: &AppConfig) {
        struct DesiredServer {
            key: String,
            server_name: String,
            agent_config: AgentMcpServerConfig,
            signature: u64,
        }
        let mut desired: Vec<DesiredServer> = Vec::new();
        let issues = mcp_config_issue_map(&config.mcp_servers);
        for server in &config.mcp_servers {
            if !server.enabled {
                continue;
            }
            let name = server.name.trim();
            if name.is_empty() {
                continue;
            }
            let key = mcp_server_config_key(server);
            if issues.contains_key(&key) {
                // Conflicting/reserved/invalid entries are never executed or
                // connected; ordinary servers still run.
                continue;
            }
            let (token, env_values) = match server.transport_kind() {
                McpTransportKind::Http => {
                    let endpoint = server
                        .endpoint
                        .as_deref()
                        .map(str::trim)
                        .unwrap_or_default();
                    if endpoint.is_empty() {
                        continue;
                    }
                    let token = server
                        .credential_ref
                        .as_deref()
                        .and_then(|reference| self.credentials.get(reference).ok().flatten())
                        .map(|secret| secret.trim().to_string())
                        .filter(|secret| !secret.is_empty());
                    (token, Vec::new())
                }
                McpTransportKind::Stdio => {
                    // Untrusted stdio commands never enter `desired`, so any
                    // existing connection for them is disconnected and removed.
                    if !self.is_stdio_trusted(server) {
                        continue;
                    }
                    let Ok(env_values) = self.resolve_saved_stdio_env(server) else {
                        continue;
                    };
                    (None, env_values)
                }
            };
            let signature = mcp_server_signature(server, token.as_deref(), &env_values);
            let agent_config = build_agent_mcp_config(name, server, &env_values, token.as_deref());
            desired.push(DesiredServer {
                key,
                server_name: name.to_string(),
                agent_config,
                signature,
            });
        }

        let mut to_disconnect: Vec<Arc<McpService>> = Vec::new();
        let mut to_start: Vec<(DesiredServer, Arc<McpService>, u64)> = Vec::new();
        {
            let mut runtime = lock(&self.runtime);
            let keep_keys: BTreeSet<String> = desired
                .iter()
                .filter(|desired| {
                    runtime
                        .mcp
                        .servers
                        .get(&desired.key)
                        .is_some_and(|entry| entry.signature == desired.signature)
                })
                .map(|desired| desired.key.clone())
                .collect();
            let existing_keys: Vec<String> = runtime.mcp.servers.keys().cloned().collect();
            for key in existing_keys {
                if keep_keys.contains(&key) {
                    continue;
                }
                if let Some(old) = runtime.mcp.servers.remove(&key) {
                    to_disconnect.push(old.service);
                }
            }
            for desired in desired {
                if runtime.mcp.servers.contains_key(&desired.key) {
                    continue;
                }
                let server_cfg = config
                    .mcp_servers
                    .iter()
                    .find(|server| mcp_server_config_key(server) == desired.key)
                    .expect("desired server comes from config.mcp_servers");
                let policy = build_policy_for_server(server_cfg);
                let service =
                    Arc::new(McpService::new(policy).with_call_timeout(MCP_CONNECT_TIMEOUT));
                runtime.mcp_generation = runtime.mcp_generation.saturating_add(1);
                let generation = runtime.mcp_generation;
                runtime.mcp.servers.insert(
                    desired.key.clone(),
                    McpServerRuntime {
                        service: Arc::clone(&service),
                        view: McpStateView::Connecting,
                        generation,
                        signature: desired.signature,
                    },
                );
                to_start.push((desired, service, generation));
            }
        }

        for service in to_disconnect {
            self.handle.spawn(async move {
                service.disconnect().await;
            });
        }

        for (desired, service, generation) in to_start {
            let server_name = desired.server_name;
            let agent_config = desired.agent_config;
            let key = desired.key;
            let inner = Arc::clone(self);
            self.handle.spawn(async move {
                let result = service.connect(agent_config).await;
                let view = match result {
                    Ok(report) => view_from_report(&report),
                    Err(error) => McpStateView::Degraded {
                        reason: format!("连接 MCP 服务 '{server_name}' 失败：{error}"),
                        allowed_tools: Vec::new(),
                        missing_whitelist: Vec::new(),
                    },
                };
                let current = {
                    let runtime = lock(&inner.runtime);
                    runtime.mcp.servers.get(&key).is_some_and(|entry| {
                        entry.generation == generation && Arc::ptr_eq(&entry.service, &service)
                    })
                };
                if !current {
                    service.disconnect().await;
                    return;
                }
                {
                    let mut runtime = lock(&inner.runtime);
                    if let Some(entry) = runtime.mcp.servers.get_mut(&key) {
                        entry.view = view;
                    }
                }
                inner.emit_snapshot();
            });
        }
    }

    // ---- sessions and runs ------------------------------------------------

    /// Whether the active model should receive real image content. Explicit
    /// config wins (`Some(true)` also overrides a learned rejection); an
    /// unknown compatible service is attempted and only blocked after the
    /// provider itself returned an explicit vision refusal.
    fn provider_supports_images(&self, model: &ResolvedModel) -> bool {
        match model.image_input {
            Some(value) => value,
            None => !self.vision_rejection_remembered(model),
        }
    }

    fn vision_rejection_remembered(&self, model: &ResolvedModel) -> bool {
        let key = vision_rejection_key(model);
        self.store
            .get_app_state(&key)
            .ok()
            .flatten()
            .is_some_and(|value| value == "true" || value == "1")
    }

    fn vision_unsupported_message(
        &self,
        config: &AppConfig,
        attachments: &[ImageAttachment],
    ) -> Option<String> {
        if !attachments.iter().any(ImageAttachment::is_image) {
            return None;
        }
        let model = config.resolved_active_model()?;
        if self.provider_supports_images(&model) {
            return None;
        }
        let reason = if model.image_input == Some(false) {
            "当前模型在配置中标记为不支持图片输入"
        } else {
            "当前服务已明确拒绝过该模型的图片输入"
        };
        Some(format!(
            "{reason}（{}）。请在模型设置中更换支持视觉的模型，或调整 config.toml 中的 image_input 配置（草稿已保留）。",
            model.model_name
        ))
    }

    fn ensure_active_session(&self, seed: &str) -> Result<SessionInfo, String> {
        if let Some(active) = self.coordinator.active_session_id()
            && let Some(session) = self.coordinator.session(&active)
        {
            return Ok(session);
        }
        let title = derive_title(seed);
        let session = self
            .store
            .create_session(&title)
            .map_err(|error| format!("创建会话失败：{error}"))?;
        self.coordinator.register_session(session.clone());
        self.store
            .switch_active_session(&session.id, None)
            .map_err(|error| format!("切换活跃会话失败：{error}"))?;
        self.coordinator
            .switch_session(&session.id)
            .map_err(|error| format!("切换活跃会话失败：{error}"))?;
        Ok(session)
    }

    fn rename_if_default(&self, session_id: &str, content: &str) -> Result<(), String> {
        let Some(session) = self
            .store
            .get_session(session_id)
            .map_err(|e| e.to_string())?
        else {
            return Ok(());
        };
        let title = session.title.trim();
        if title == DEFAULT_SESSION_TITLE || title.is_empty() {
            let derived = derive_title(content);
            self.store
                .update_session_title(session_id, &derived)
                .map_err(|error| error.to_string())?;
            self.coordinator.set_session_title(session_id, derived);
        }
        Ok(())
    }

    fn persist_user_message(
        &self,
        session_id: &str,
        content: &str,
        created_at: DateTime<Utc>,
        attachments: Vec<ImageAttachment>,
    ) {
        let message = ChatMessage {
            id: format!("user-{}", Uuid::new_v4()),
            session_id: session_id.to_string(),
            role: MessageRole::User,
            content: content.to_string(),
            sources: Vec::new(),
            format_version: CURRENT_MESSAGE_FORMAT_VERSION,
            provider_metadata: None,
            created_at,
            attachments,
        };
        if let Err(error) = self.store.commit_message(&message) {
            tracing::warn!(%error, "failed to persist user message");
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn start_agent_run(
        self: &Arc<Self>,
        config: &AppConfig,
        api_key: &str,
        session_id: &str,
        run: RunState,
        prompt: String,
        attachments: Vec<ImageAttachment>,
        history: Vec<ChatMessage>,
    ) -> Result<(), String> {
        // Bind this run to the session workspace root at start time. Active
        // and queued runs keep using the original root even if the UI later
        // switches the active session to a different folder.
        let workspace_paths = self.workspace_paths_for_session(session_id)?;
        // Expand a leading `/skill-name [request]` only for the model request;
        // the persisted user message keeps the raw text.
        let assets = self.memory_skills(true);
        let prompt = match parse_skill_invocation(&prompt, &assets.view.skills) {
            Some((skill, request)) => format_skill_invocation_prompt(skill, request),
            None => prompt,
        };
        let now = run.created_at;
        let assistant = ChatMessage {
            id: format!("assistant-{}", run.id),
            session_id: session_id.to_string(),
            role: MessageRole::Assistant,
            content: String::new(),
            sources: Vec::new(),
            format_version: CURRENT_MESSAGE_FORMAT_VERSION,
            provider_metadata: Some(serde_json::json!({ "run_id": run.id })),
            created_at: now,
            attachments: Vec::new(),
        };
        self.store
            .append_message(&assistant)
            .map_err(|error| format!("保存助手占位消息失败：{error}"))?;
        self.store
            .upsert_run(&run)
            .map_err(|error| format!("保存运行状态失败：{error}"))?;

        let adapter = match self.build_chat_adapter(
            config,
            api_key,
            session_id,
            &assets.catalog,
            &workspace_paths,
        ) {
            Ok(adapter) => adapter,
            Err(error) => {
                let message = format!("无法启动模型请求：{error}");
                self.finalize_failed_start(session_id, &run, &assistant.id, &message);
                return Err(message);
            }
        };
        let buffer = Arc::new(Mutex::new(RunBuffer {
            assistant_message_id: assistant.id.clone(),
            persisted_run: Some(run.clone()),
            ..RunBuffer::default()
        }));
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let cancel_notify = Arc::new(Notify::new());
        let active = Arc::new(ActiveRun {
            run_id: run.id.clone(),
            adapter: adapter.clone(),
            buffer: buffer.clone(),
            cancel_flag: cancel_flag.clone(),
            cancel_notify: cancel_notify.clone(),
        });
        {
            let mut runtime = lock(&self.runtime);
            runtime.active_runs.insert(session_id.to_string(), active);
        }
        let vision_rejection_key = if !attachments.iter().any(ImageAttachment::is_image) {
            None
        } else {
            config
                .resolved_active_model()
                .map(|model| vision_rejection_key(&model))
        };
        let inner = self.clone();
        let session_id_owned = session_id.to_string();
        let run_id = run.id.clone();
        let prompt_for_task = prompt;
        let inner_for_task = inner.clone();
        self.handle.spawn(async move {
            inner_for_task
                .execute_run(RunExecution {
                    session_id: session_id_owned,
                    run_id,
                    prompt: prompt_for_task,
                    attachments,
                    history,
                    adapter,
                    buffer,
                    cancel_flag,
                    cancel_notify,
                    vision_rejection_key,
                })
                .await;
            drop(inner);
        });
        Ok(())
    }

    fn finalize_failed_start(
        &self,
        session_id: &str,
        run: &RunState,
        assistant_id: &str,
        message: &str,
    ) {
        let _ = self.store.update_message(assistant_id, "", &[]);
        // Synthesize a terminal event through the coordinator so the queue is
        // paused and the run marked failed.
        let event = AppEvent {
            session_id: session_id.to_string(),
            run_id: run.id.clone(),
            seq: 1,
            timestamp: Utc::now(),
            kind: AppEventKind::RunFinished {
                status: RunStatus::Failed,
                message: Some(message.to_string()),
            },
        };
        let _ = self.coordinator.handle_event(event.clone());
        if let Some(updated) = self.coordinator.run(&run.id) {
            let _ = self.store.upsert_run(&updated);
        }
        let _ = self.store.append_message(&ChatMessage {
            id: format!("notice-{}", Uuid::new_v4()),
            session_id: session_id.to_string(),
            role: MessageRole::System,
            content: format!("本轮失败（模型）：{message}"),
            sources: Vec::new(),
            format_version: CURRENT_MESSAGE_FORMAT_VERSION,
            provider_metadata: None,
            created_at: Utc::now(),
            attachments: Vec::new(),
        });
        let _ = self.store.set_queue_paused(session_id, true);
        self.clear_pending_for_session(session_id);
        self.emit(BackendEvent::App(event));
    }

    fn dispatch_next(self: &Arc<Self>, session_id: &str) -> Result<bool, String> {
        let config = lock(&self.config).clone();
        let api_key = if config.is_model_configured() {
            self.model_api_key(&config)
        } else {
            None
        };
        let Some(api_key) = api_key else {
            // Keep the queue paused until the model is configured again.
            let _ = self.coordinator.pause_queue(session_id);
            let _ = self.store.set_queue_paused(session_id, true);
            self.emit(BackendEvent::Notice(Notice {
                level: NoticeLevel::Warning,
                message: "队列已暂停：请先完成模型与 API Key 配置后继续队列。".to_string(),
                action: Some(NoticeAction::OpenModelSettings),
            }));
            self.emit_snapshot();
            return Ok(false);
        };
        let queue_ready = self
            .coordinator
            .queue_state(session_id)
            .map(|state| state == QueueState::Active)
            .unwrap_or(false)
            && !self
                .coordinator
                .queued_messages(session_id)
                .unwrap_or_default()
                .is_empty();
        if queue_ready && let Err(error) = self.workspace_paths_for_session(session_id) {
            let _ = self.coordinator.pause_queue(session_id);
            let _ = self.store.set_queue_paused(session_id, true);
            self.emit(BackendEvent::Notice(Notice {
                level: NoticeLevel::Warning,
                message: format!("队列已暂停：{error}"),
                action: Some(NoticeAction::ChooseWorkspace),
            }));
            self.emit_snapshot();
            return Ok(false);
        }
        let Some(dispatch) = self
            .coordinator
            .dispatch_next(session_id)
            .map_err(|error| format!("派发队列失败：{error}"))?
        else {
            return Ok(false);
        };
        let queued = dispatch.queued_message;
        let run = dispatch.run;
        let history = self
            .store
            .list_messages(session_id)
            .map_err(|error| format!("读取历史失败：{error}"))?;
        // Persist as a user message without touching the current draft.
        let user_message = ChatMessage {
            id: format!("user-{}", Uuid::new_v4()),
            session_id: session_id.to_string(),
            role: MessageRole::User,
            content: queued.content.clone(),
            sources: Vec::new(),
            format_version: CURRENT_MESSAGE_FORMAT_VERSION,
            provider_metadata: None,
            created_at: run.created_at,
            attachments: Vec::new(),
        };
        if let Err(error) = self.store.append_message(&user_message) {
            tracing::warn!(%error, "failed to persist queued user message");
        }
        let _ = self.store.delete_queued_message(&queued.id);
        let _ = self.rename_if_default(session_id, &queued.content);
        if let Err(error) = self.start_agent_run(
            &config,
            &api_key,
            session_id,
            run,
            queued.content,
            Vec::new(),
            history,
        ) {
            self.emit(BackendEvent::Notice(Notice {
                level: NoticeLevel::Error,
                message: error,
                action: Some(NoticeAction::RetryLast),
            }));
        }
        self.emit_snapshot();
        Ok(true)
    }

    fn build_chat_adapter(
        self: &Arc<Self>,
        config: &AppConfig,
        api_key: &str,
        session_id: &str,
        catalog: &SkillCatalog,
        workspace_paths: &AppPaths,
    ) -> Result<Arc<AgentAdapter>, String> {
        let (mcp_policy, mcp_services, mcp_search_connected) = {
            let runtime = lock(&self.runtime);
            let services: Vec<Arc<McpService>> = runtime
                .mcp
                .servers
                .values()
                .map(|entry| Arc::clone(&entry.service))
                .collect();
            let search_connected = runtime
                .mcp
                .servers
                .values()
                .any(|entry| mcp_state_has_search_tool(&entry.view));
            (build_policy(config), services, search_connected)
        };
        let active_model = config
            .resolved_active_model()
            .ok_or_else(|| "模型尚未配置".to_string())?;
        let provider = ProviderConfig::new(
            active_model.endpoint.trim(),
            active_model.model_name.trim(),
            api_key,
        )
        .map_err(|error| error.to_string())?
        .with_timeout(MODEL_PROVIDER_TIMEOUT)
        .with_image_input(self.provider_supports_images(&active_model))
        .with_system_prompt(build_chat_system_prompt(
            workspace_paths,
            &catalog.excluding_disabled(&config.disabled_skills),
            self.access_mode(),
            mcp_search_connected,
            Some(&active_model),
        ));
        let policy: Arc<dyn ToolPolicy> = Arc::new(
            MetisToolPolicy::new(workspace_paths.clone())
                .with_shared_skills_dir(self.shared_skills_dir.clone())
                .with_access_mode(Arc::clone(&self.access_mode))
                .with_mcp_policy(mcp_policy),
        );
        let mut active_secrets: Vec<String> = Vec::new();
        if !api_key.trim().is_empty() {
            active_secrets.push(api_key.trim().to_string());
        }
        let is_legacy_only = config.model_providers.is_empty();
        for model_provider in &config.effective_model_providers() {
            if let Some(secret) = self.provider_api_key(model_provider, is_legacy_only)
                && !active_secrets.iter().any(|existing| existing == &secret)
            {
                active_secrets.push(secret);
            }
        }
        for server in &config.mcp_servers {
            if let Some(reference) = server.credential_ref.as_deref()
                && let Ok(Some(token)) = self.credentials.get(reference)
                && !token.trim().is_empty()
            {
                active_secrets.push(token.trim().to_string());
            }
            for reference in server.env_refs.values() {
                if let Ok(Some(secret)) = self.credentials.get(reference)
                    && !secret.trim().is_empty()
                    && !active_secrets.iter().any(|existing| existing == &secret)
                {
                    active_secrets.push(secret);
                }
            }
        }
        let mut adapter_config = AdapterConfig::new(provider, policy)
            .with_run_timeout(RUN_TIMEOUT)
            .with_approval_handler(Arc::new(DesktopApprovalHandler::new(self, session_id)));
        for service in mcp_services {
            adapter_config = adapter_config.with_mcp_service(service);
        }
        for registration in builtin_tool_registrations_with_secrets(
            workspace_paths,
            Arc::new(RwLock::new(active_secrets)),
        ) {
            adapter_config = adapter_config.with_registration(registration);
        }
        Ok(Arc::new(AgentAdapter::new(adapter_config)))
    }

    fn build_translation_adapter(
        &self,
        config: &AppConfig,
        api_key: &str,
    ) -> Result<Arc<AgentAdapter>, String> {
        let active_model = config
            .resolved_active_model()
            .ok_or_else(|| "模型尚未配置".to_string())?;
        let provider = ProviderConfig::new(
            active_model.endpoint.trim(),
            active_model.model_name.trim(),
            api_key,
        )
        .map_err(|error| error.to_string())?
        .with_timeout(MODEL_PROVIDER_TIMEOUT)
        .with_system_prompt(TRANSLATION_SYSTEM_PROMPT);
        let policy: Arc<dyn ToolPolicy> = Arc::new(ReadOnlyToolPolicy::empty());
        let adapter_config = AdapterConfig::new(provider, policy).with_run_timeout(RUN_TIMEOUT);
        Ok(Arc::new(AgentAdapter::new(adapter_config)))
    }

    async fn execute_run(self: Arc<Self>, execution: RunExecution) {
        let RunExecution {
            session_id,
            run_id,
            prompt,
            attachments,
            history,
            adapter,
            buffer,
            cancel_flag,
            cancel_notify,
            vision_rejection_key,
        } = execution;
        let (tx, mut rx) = unbounded_channel::<AppEvent>();
        let request = RunRequest::new(session_id.clone(), run_id.clone(), prompt)
            .with_history(history)
            .with_attachments(attachments);
        let adapter_for_run = adapter.clone();
        let run_fut = async move { adapter_for_run.run_turn(request, tx).await };
        tokio::pin!(run_fut);
        let mut outcome: Option<Result<RunOutcome, AdapterError>> = None;
        let mut flush_interval = tokio::time::interval(STREAM_FLUSH_INTERVAL);
        flush_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut cancelled = false;

        loop {
            if cancel_flag.load(Ordering::SeqCst) {
                cancelled = true;
                break;
            }
            tokio::select! {
                biased;
                _ = cancel_notify.notified() => {
                    cancelled = true;
                    break;
                }
                result = &mut run_fut, if outcome.is_none() => {
                    outcome = Some(result);
                    while let Ok(event) = rx.try_recv() {
                        if cancel_flag.load(Ordering::SeqCst) {
                            cancelled = true;
                            break;
                        }
                        self.process_agent_event(&session_id, &run_id, &buffer, event);
                    }
                    break;
                }
                // Keep the coalesced flusher ahead of the event stream so a
                // continuous burst of deltas cannot starve periodic checkpoints.
                _ = flush_interval.tick() => {
                    if !cancel_flag.load(Ordering::SeqCst) {
                        self.flush_run_buffer(&run_id, &buffer);
                    }
                }
                event = rx.recv() => {
                    if let Some(event) = event {
                        if cancel_flag.load(Ordering::SeqCst) {
                            cancelled = true;
                            break;
                        }
                        self.process_agent_event(&session_id, &run_id, &buffer, event);
                    }
                }
            }
        }

        if cancelled || cancel_flag.load(Ordering::SeqCst) {
            return;
        }

        let outcome = match outcome {
            Some(result) => result,
            None => return,
        };
        self.finalize_run(
            &session_id,
            &run_id,
            &buffer,
            outcome,
            vision_rejection_key.as_deref(),
        );
    }

    fn process_agent_event(
        self: &Arc<Self>,
        session_id: &str,
        run_id: &str,
        buffer: &Arc<Mutex<RunBuffer>>,
        event: AppEvent,
    ) {
        if event.run_id != run_id || event.session_id != session_id {
            return;
        }
        // Hold the lifecycle lock from coordinator acceptance through buffer
        // append and UI emit for every event, including TextDelta. Cancellation
        // and finalization therefore observe the exact set of deltas already
        // emitted to the UI, and an older coalesced progress write can never
        // overwrite a terminal state.
        let _lifecycle = lock(&self.lifecycle_lock);
        let applied = match self.coordinator.handle_event(event.clone()) {
            Ok(applied) => applied,
            Err(error) => {
                tracing::warn!(%error, run_id, "coordinator rejected agent event");
                return;
            }
        };
        {
            let mut guard = lock(buffer);
            guard.last_seq = event.seq.max(guard.last_seq);
        }
        let mut snapshot_needed = false;
        match &event.kind {
            AppEventKind::RunStarted => {
                snapshot_needed = true;
            }
            AppEventKind::TextDelta { delta } => {
                // Keep deltas in memory and forward them as UI events only.
                lock(buffer).text.push_str(delta);
            }
            AppEventKind::ToolApprovalRequired { .. } => {
                snapshot_needed = true;
            }
            AppEventKind::ToolRequested { tool_call_id, .. } => {
                if let Some(record) = self.coordinator.tool_call(tool_call_id) {
                    let _ = self.store.upsert_tool_call(&record);
                }
                snapshot_needed = true;
            }
            AppEventKind::ToolFinished { receipt } => {
                self.invalidate_memory_skills();
                if let Some(record) = self.coordinator.tool_call(&receipt.tool_call_id) {
                    let _ = self.store.upsert_tool_call(&record);
                }
                snapshot_needed = true;
            }
            AppEventKind::SourcesAttached { sources } => {
                lock(buffer).sources = sources.clone();
                snapshot_needed = true;
            }
            AppEventKind::RunTruncated { .. } => {
                snapshot_needed = true;
            }
            AppEventKind::RunFinished { .. } => {
                // Finalization emits an authoritative snapshot; the terminal
                // run state itself is still persisted immediately below.
            }
        }
        if !matches!(&event.kind, AppEventKind::TextDelta { .. }) {
            // Flush any buffered text/sources together with the latest run
            // state. For RunFinished this durably records the terminal status
            // before any later timer tick can run.
            self.flush_run_buffer_locked(run_id, buffer);
        }
        self.emit(BackendEvent::App(event));
        if snapshot_needed {
            self.emit_snapshot();
        }
        let _ = applied;
    }

    fn flush_run_buffer(&self, run_id: &str, buffer: &Arc<Mutex<RunBuffer>>) {
        let _lifecycle = lock(&self.lifecycle_lock);
        self.flush_run_buffer_locked(run_id, buffer);
    }

    /// Persist buffered assistant text/sources and the latest run progress.
    /// Caller must hold `lifecycle_lock`. Returns `true` when everything
    /// pending was written (or nothing was pending).
    fn flush_run_buffer_locked(&self, run_id: &str, buffer: &Arc<Mutex<RunBuffer>>) -> bool {
        let pending_message = {
            let guard = lock(buffer);
            if guard.text.len() != guard.persisted_len || guard.sources != guard.persisted_sources {
                Some((
                    guard.assistant_message_id.clone(),
                    guard.text.clone(),
                    guard.sources.clone(),
                ))
            } else {
                None
            }
        };
        let message_ok = match pending_message {
            Some((assistant_id, text, sources)) => {
                if self
                    .store
                    .update_message(&assistant_id, &text, &sources)
                    .is_ok()
                {
                    let mut guard = lock(buffer);
                    guard.persisted_len = text.len();
                    guard.persisted_sources = sources;
                    true
                } else {
                    false
                }
            }
            None => true,
        };
        let run_ok = if let Some(run) = self.coordinator.run(run_id) {
            let needs_write = {
                let guard = lock(buffer);
                guard.persisted_run.as_ref() != Some(&run)
            };
            if needs_write {
                if self.store.upsert_run(&run).is_ok() {
                    lock(buffer).persisted_run = Some(run);
                    true
                } else {
                    false
                }
            } else {
                true
            }
        } else {
            true
        };
        message_ok && run_ok
    }

    /// Finalization and cancellation retry once if a store write failed;
    /// already-persisted pieces are skipped because their buffer markers moved.
    fn flush_run_buffer_with_retry_locked(&self, run_id: &str, buffer: &Arc<Mutex<RunBuffer>>) {
        if !self.flush_run_buffer_locked(run_id, buffer) {
            let _ = self.flush_run_buffer_locked(run_id, buffer);
        }
    }

    fn finalize_run(
        self: &Arc<Self>,
        session_id: &str,
        run_id: &str,
        buffer: &Arc<Mutex<RunBuffer>>,
        outcome: Result<RunOutcome, AdapterError>,
        vision_rejection_key: Option<&str>,
    ) {
        let _lifecycle = lock(&self.lifecycle_lock);
        let still_current = {
            let runtime = lock(&self.runtime);
            runtime
                .active_runs
                .get(session_id)
                .is_some_and(|active| active.run_id == run_id)
        };
        if !still_current {
            // A regenerate truncated this run's history and already started a
            // replacement run; never touch the new transcript or run slot.
            return;
        }
        // Make sure every event emitted before the run returned reached the
        // coordinator (the execute loop drains, but be defensive).
        let (status, message, truncated, truncation_reason) = match outcome {
            Ok(outcome) => (
                outcome.status,
                outcome.message,
                outcome.truncated,
                outcome.truncation_reason,
            ),
            Err(error) => {
                let message = format!("模型请求失败：{error}");
                let next_seq = {
                    let guard = lock(buffer);
                    guard.last_seq.saturating_add(1)
                };
                let event = AppEvent {
                    session_id: session_id.to_string(),
                    run_id: run_id.to_string(),
                    seq: next_seq,
                    timestamp: Utc::now(),
                    kind: AppEventKind::RunFinished {
                        status: RunStatus::Failed,
                        message: Some(message.clone()),
                    },
                };
                if self.coordinator.handle_event(event.clone()).is_ok() {
                    lock(buffer).last_seq = next_seq;
                    self.emit(BackendEvent::App(event));
                }
                (RunStatus::Failed, Some(message), false, None)
            }
        };

        if status == RunStatus::Failed
            && let Some(key) = vision_rejection_key
            && message.as_deref().is_some_and(explicit_vision_rejection)
        {
            let _ = self.store.set_app_state(key, Some("true"));
        }

        self.flush_run_buffer_with_retry_locked(run_id, buffer);

        let tool_calls = self.coordinator.tool_calls_for_run(run_id);
        for record in &tool_calls {
            let _ = self.store.upsert_tool_call(record);
        }
        let updated_run = self
            .coordinator
            .run(run_id)
            .or_else(|| self.store.get_run(run_id).ok().flatten());

        let failed = status != RunStatus::Succeeded || truncated;
        if failed {
            let reason = truncation_reason
                .clone()
                .or_else(|| message.clone())
                .unwrap_or_else(|| match status {
                    RunStatus::Cancelled => "本轮已取消".to_string(),
                    RunStatus::Unverified => "本轮结果未验证".to_string(),
                    _ => "模型返回错误".to_string(),
                });
            let step = updated_run
                .as_ref()
                .map(|run| classify_failure(run, &tool_calls))
                .unwrap_or_else(|| "模型".to_string());
            let notice_text = if status == RunStatus::Cancelled {
                format!("已取消本轮：{reason}")
            } else if truncated {
                format!("本轮输出被截断（{step}）：{reason}")
            } else {
                format!("本轮失败（{step}）：{reason}")
            };
            let _ = self.store.append_message(&ChatMessage {
                id: format!("notice-{}", Uuid::new_v4()),
                session_id: session_id.to_string(),
                role: MessageRole::System,
                content: notice_text,
                sources: Vec::new(),
                format_version: CURRENT_MESSAGE_FORMAT_VERSION,
                provider_metadata: None,
                created_at: Utc::now(),
                attachments: Vec::new(),
            });
            let _ = self.store.set_queue_paused(session_id, true);
        }

        self.clear_pending_for_session(session_id);
        {
            let mut runtime = lock(&self.runtime);
            if runtime
                .active_runs
                .get(session_id)
                .is_some_and(|active| active.run_id == run_id)
            {
                runtime.active_runs.remove(session_id);
            }
        }
        self.emit_snapshot();
        let _ = self.dispatch_next(session_id);
    }

    fn cancel_session_run(&self, session_id: &str) -> Result<(), String> {
        // Capture the targeted run before taking lifecycle_lock so a run that
        // finishes while we wait (and a replacement run dispatched afterwards)
        // is never mistaken for the one the user asked to cancel.
        let target_run_id = {
            let runtime = lock(&self.runtime);
            match runtime.active_runs.get(session_id) {
                Some(active) => active.run_id.clone(),
                None => return Err("当前会话没有运行中的任务".to_string()),
            }
        };
        // Lock order is lifecycle_lock -> runtime everywhere (finalize_run,
        // clear_history, process_agent_event and this function).
        let _lifecycle = lock(&self.lifecycle_lock);
        let coordinator_matches = self
            .coordinator
            .active_run(session_id)
            .map_err(|error| format!("读取运行状态失败：{error}"))?
            .is_some_and(|run| run.id == target_run_id);
        if !coordinator_matches {
            return Err("当前会话没有运行中的任务".to_string());
        }
        let active = {
            let mut runtime = lock(&self.runtime);
            match runtime.active_runs.get(session_id) {
                Some(active) if active.run_id == target_run_id => runtime
                    .active_runs
                    .remove(session_id)
                    .expect("active run checked under runtime lock"),
                _ => return Err("当前会话没有运行中的任务".to_string()),
            }
        };
        active.cancel_flag.store(true, Ordering::SeqCst);
        active.cancel_notify.notify_waiters();
        active.adapter.cancel();
        self.clear_pending_for_session(session_id);

        if let Err(error) = self.coordinator.cancel_run(session_id) {
            tracing::warn!(%error, "coordinator cancel_run failed");
            self.emit_snapshot();
            return Err(format!("取消运行失败：{error}"));
        }
        self.flush_run_buffer_with_retry_locked(&active.run_id, &active.buffer);
        let text = {
            let guard = lock(&active.buffer);
            guard.text.clone()
        };
        for record in self.coordinator.tool_calls_for_run(&active.run_id) {
            let _ = self.store.upsert_tool_call(&record);
        }
        let _ = self.store.set_queue_paused(session_id, true);
        let _ = self.store.append_message(&ChatMessage {
            id: format!("notice-{}", Uuid::new_v4()),
            session_id: session_id.to_string(),
            role: MessageRole::System,
            content: format!("已取消本轮（已保留已生成内容）：{}", text.chars().count()),
            sources: Vec::new(),
            format_version: CURRENT_MESSAGE_FORMAT_VERSION,
            provider_metadata: None,
            created_at: Utc::now(),
            attachments: Vec::new(),
        });
        self.emit_snapshot();
        Ok(())
    }

    fn cancel_translation(&self) {
        let active = {
            let mut runtime = lock(&self.runtime);
            runtime.translation.take()
        };
        if let Some(active) = active {
            active.cancel_flag.store(true, Ordering::SeqCst);
            active.cancel_notify.notify_waiters();
            active.adapter.cancel();
        }
    }

    fn cancel_all_runs(&self) {
        let runs: Vec<Arc<ActiveRun>> = {
            let mut runtime = lock(&self.runtime);
            runtime
                .active_runs
                .drain()
                .map(|(_, active)| active)
                .collect()
        };
        for active in runs {
            active.cancel_flag.store(true, Ordering::SeqCst);
            active.cancel_notify.notify_waiters();
            active.adapter.cancel();
        }
        self.clear_all_pending();
        self.cancel_translation();
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn validate_endpoint(value: &str, label: &str) -> Result<String, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(format!("请填写 {label}"));
    }
    if !(trimmed.starts_with("http://") || trimmed.starts_with("https://")) {
        return Err(format!("{label} 必须以 http:// 或 https:// 开头"));
    }
    Ok(trimmed.to_string())
}

fn mcp_url_param_is_sensitive(name: &str) -> bool {
    let normalized = name.trim().to_ascii_lowercase().replace('-', "_");
    if normalized.is_empty() {
        return false;
    }
    const SENSITIVE: &[&str] = &[
        "token",
        "secret",
        "api_key",
        "apikey",
        "password",
        "passwd",
        "credential",
        "signature",
        "authorization",
        "bearer",
        "auth",
    ];
    normalized == "key"
        || normalized == "sig"
        || SENSITIVE.iter().any(|part| normalized.contains(part))
}

/// MCP-specific endpoint validation. Keeps URL userinfo and obvious
/// credential/token query parameters out of plaintext `config.toml`, and is
/// intentionally separate from the generic provider endpoint validator.
fn validate_mcp_endpoint(value: &str, label: &str) -> Result<String, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(format!("请填写 {label}"));
    }
    if trimmed
        .chars()
        .any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return Err(format!("{label} 不能包含空白或控制字符"));
    }
    let rest = if let Some(rest) = trimmed.strip_prefix("http://") {
        rest
    } else if let Some(rest) = trimmed.strip_prefix("https://") {
        rest
    } else {
        return Err(format!("{label} 必须以 http:// 或 https:// 开头"));
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() {
        return Err(format!("{label} 缺少主机名"));
    }
    if authority.contains('@') {
        return Err(format!("{label} 不能包含用户名/密码等 URL userinfo 凭据"));
    }
    let after_authority = &rest[authority_end..];
    let without_fragment = after_authority
        .split_once('#')
        .map(|(before, _)| before)
        .unwrap_or(after_authority);
    if let Some((_, query)) = without_fragment.split_once('?') {
        for pair in query.split('&') {
            if pair.is_empty() {
                continue;
            }
            let name = pair.split_once('=').map(|(name, _)| name).unwrap_or(pair);
            if mcp_url_param_is_sensitive(name) {
                return Err(format!(
                    "{label} 不能包含 token、密钥等敏感查询参数，请改用 Bearer Token 字段"
                ));
            }
        }
    }
    if let Some((_, fragment)) = after_authority.split_once('#') {
        for pair in fragment.split('&') {
            let name = pair.split_once('=').map(|(name, _)| name).unwrap_or(pair);
            if mcp_url_param_is_sensitive(name) {
                return Err(format!("{label} 不能包含 token、密钥等敏感片段"));
            }
        }
    }
    Ok(trimmed.to_string())
}

/// Parse a comma / newline / whitespace separated tool whitelist.
pub fn parse_tool_list(input: &str) -> Vec<String> {
    let mut tools = Vec::new();
    for part in input.split([',', '，', ';', '；', '\n', '\r']) {
        for token in part.split_whitespace() {
            let token = token.trim();
            if !token.is_empty() && !tools.iter().any(|existing| existing == token) {
                tools.push(token.to_string());
            }
        }
    }
    tools
}

/// Parse one or more model IDs separated by commas, semicolons, or newlines.
pub fn parse_model_id_input(input: &str) -> Vec<String> {
    let mut models = Vec::new();
    for part in input.split([',', '，', ';', '；', '\n', '\r']) {
        let trimmed = part.trim();
        if !trimmed.is_empty() && !models.iter().any(|existing| existing == trimmed) {
            models.push(trimmed.to_string());
        }
    }
    models
}

fn deduplicate_model_ids(raw: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for item in raw {
        for parsed in parse_model_id_input(item) {
            if !out.iter().any(|existing| existing == &parsed) {
                out.push(parsed);
            }
        }
    }
    out
}

/// Stable per-provider-model key for remembering an explicit provider vision
/// refusal. Endpoint changes produce a new key so a reconfigured upstream gets
/// a fresh attempt.
fn vision_rejection_key(model: &ResolvedModel) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in model.endpoint.trim().bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!(
        "model_vision_rejected:{}:{}:{hash:016x}",
        model.provider_id, model.model_name
    )
}

/// Conservatively detect an explicit provider refusal of image/vision input.
/// Only HTTP 400/415/422 responses that name image/vision input *and* carry an
/// explicit refusal phrase qualify; generic 400s (bad schema, invalid image
/// size, unsupported sampling parameter, auth/rate errors) are never learned
/// as a vision capability rejection.
fn explicit_vision_rejection(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    let Some(status) = parse_http_status(&lower) else {
        return false;
    };
    if !matches!(status, 400 | 415 | 422) {
        return false;
    }
    const SUBJECTS: &[&str] = &[
        "image input",
        "image_input",
        "image url",
        "image_url",
        "image content",
        "image block",
        "image attachment",
        "image attachments",
        "image message",
        "image messages",
        "vision",
        "multimodal",
        "multi-modal",
        "图片输入",
        "图片内容",
        "图片附件",
        "图片消息",
        "视觉",
        "多模态",
    ];
    const REFUSALS: &[&str] = &[
        "not supported",
        "unsupported",
        "not support",
        "does not support",
        "doesn't support",
        "do not support",
        "not enabled",
        "not available",
        "not allowed",
        "not accepted",
        "only supports text",
        "only supported for text",
        "text-only",
        "text only",
        "unknown variant",
        "unrecognized",
        "not implemented",
        "不支持",
        "无法处理",
        "仅支持文本",
        "纯文本",
        "未启用",
        "不可用",
        "不接受",
    ];
    !message.is_empty()
        && SUBJECTS.iter().any(|keyword| lower.contains(keyword))
        && REFUSALS.iter().any(|keyword| lower.contains(keyword))
}

fn parse_http_status(lower_message: &str) -> Option<u16> {
    let index = lower_message.find("http ")?;
    let digits: String = lower_message[index + 5..]
        .chars()
        .take_while(|ch| ch.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

fn materialize_model_providers(config: &mut AppConfig) {
    if !config.model_providers.is_empty() {
        return;
    }
    let effective = config.effective_model_providers();
    if effective.is_empty() {
        return;
    }
    if config.active_model.is_none()
        && let Some(first) = effective.first()
        && let Some(model_name) = first.models.first()
    {
        config.active_model = Some(ActiveModelRef {
            provider_id: first.id.clone(),
            model_name: model_name.clone(),
        });
    }
    config.model_providers = effective;
}

fn allocate_provider_id(existing: &[ModelProviderConfig], name: &str, endpoint: &str) -> String {
    if existing.is_empty() {
        return "default".to_string();
    }
    let seed = if !name.trim().is_empty() {
        name.trim().to_string()
    } else {
        default_provider_display_name(endpoint, "provider")
    };
    let slug: String = seed
        .to_ascii_lowercase()
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
        .collect();
    let collapsed = slug
        .split('-')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    let base = if collapsed.is_empty() {
        "provider".to_string()
    } else {
        collapsed.chars().take(28).collect()
    };
    if !existing
        .iter()
        .any(|provider| provider.id.eq_ignore_ascii_case(&base))
    {
        return base;
    }
    let mut suffix = 2usize;
    loop {
        let candidate = format!("{base}-{suffix}");
        if !existing
            .iter()
            .any(|provider| provider.id.eq_ignore_ascii_case(&candidate))
        {
            return candidate;
        }
        suffix += 1;
    }
}

fn validate_references(paths: &AppPaths, files: &[ImageAttachment]) -> Result<(), SubmitError> {
    for file in files {
        if let Some(metis_core::FileSource::Workspace { root, relative }) = &file.source {
            let candidate = root.join(relative);
            if root != &paths.workspace_dir
                || !paths.is_within_workspace(&candidate)
                || paths.checked_input_file(&candidate).is_err()
            {
                return Err(SubmitError::InvalidReference {
                    id: file.id.clone(),
                    message: format!("@{relative} 已失效，请在当前工作区重新选择"),
                });
            }
        }
    }
    Ok(())
}

/// Validate and normalize a submitted message plus its image attachments.
///
/// - Rejects unsupported mime types, empty/oversized payloads, and invalid
///   ordinals instead of silently dropping images.
/// - Attachment-only messages get synthesized numbered text references.
/// - References that do not match the actual `#图片N` token span are cleared
///   so typed lookalike text is never associated with an image.
fn normalize_submission(
    content: String,
    attachments: Vec<ImageAttachment>,
) -> Result<(String, Vec<ImageAttachment>), SubmitError> {
    if attachments.len() > metis_core::MAX_FILES {
        return Err(SubmitError::Internal(
            "单条消息最多添加 12 个文件或引用".into(),
        ));
    }
    let mut text_size = 0;
    if attachments.iter().filter(|file| file.is_image()).count() > MAX_IMAGE_ATTACHMENTS {
        return Err(SubmitError::Internal(format!(
            "单条消息最多附带 {MAX_IMAGE_ATTACHMENTS} 张图片。"
        )));
    }
    let mut normalized = Vec::with_capacity(attachments.len());
    let mut seen_ids = std::collections::HashSet::new();
    for mut attachment in attachments {
        if attachment.id.trim().is_empty() || !seen_ids.insert(attachment.id.clone()) {
            attachment.id = format!("img-{}", Uuid::new_v4());
            seen_ids.insert(attachment.id.clone());
        }
        match &attachment.source {
            Some(metis_core::FileSource::Workspace { .. }) => {
                if attachment.reference.is_none_or(|span| {
                    content.get(span.start..span.end) != Some(attachment.label().as_str())
                }) || !attachment.bytes.is_empty()
                {
                    return Err(SubmitError::Internal("工作区引用失效，请重新选择".into()));
                }
                normalized.push(attachment);
                continue;
            }
            Some(metis_core::FileSource::External(_)) if attachment.mime_type == "text/plain" => {
                text_size += attachment.bytes.len();
                if text_size > metis_core::MAX_TEXT_BYTES
                    || std::str::from_utf8(&attachment.bytes).is_err()
                {
                    return Err(SubmitError::Internal(
                        "请使用合计不超过 128 KiB 的 UTF-8 文本附件".into(),
                    ));
                }
                normalized.push(attachment);
                continue;
            }
            _ => {}
        }
        if attachment.bytes.is_empty() {
            return Err(SubmitError::Internal(
                "图片内容为空，无法发送。".to_string(),
            ));
        }
        if attachment.bytes.len() > MAX_IMAGE_ATTACHMENT_BYTES {
            return Err(SubmitError::Internal(format!(
                "单张图片不能超过 {} MB。",
                MAX_IMAGE_ATTACHMENT_BYTES / (1024 * 1024)
            )));
        }
        if !matches!(
            attachment.mime_type.as_str(),
            "image/png" | "image/jpeg" | "image/gif" | "image/webp"
        ) {
            return Err(SubmitError::Internal(format!(
                "不支持的图片格式：{}",
                attachment.mime_type
            )));
        }
        if attachment.width == 0 || attachment.height == 0 || attachment.number == 0 {
            return Err(SubmitError::Internal(
                "图片元数据无效，无法发送。".to_string(),
            ));
        }
        normalized.push(attachment);
    }

    let mut content = content;
    if content.trim().is_empty() && !normalized.is_empty() {
        let mut synthesized = String::new();
        for (index, attachment) in normalized.iter_mut().enumerate() {
            if index > 0 {
                synthesized.push(' ');
            }
            let label = attachment.label();
            let start = synthesized.len();
            synthesized.push_str(&label);
            let end = synthesized.len();
            attachment.reference = Some(ImageReference { start, end });
        }
        content = synthesized;
    } else {
        for attachment in &mut normalized {
            let Some(reference) = attachment.reference else {
                continue;
            };
            let label = attachment.label();
            let valid = reference.start <= reference.end
                && reference.end <= content.len()
                && content.is_char_boundary(reference.start)
                && content.is_char_boundary(reference.end)
                && content.get(reference.start..reference.end) == Some(label.as_str());
            if !valid {
                attachment.reference = None;
            }
        }
    }
    Ok((content, normalized))
}

fn derive_title(seed: &str) -> String {
    let trimmed = seed.trim();
    if trimmed.is_empty() {
        return DEFAULT_SESSION_TITLE.to_string();
    }
    let first_line = trimmed.lines().next().unwrap_or(trimmed).trim();
    let mut title: String = first_line.chars().take(24).collect();
    if first_line.chars().count() > 24 {
        title.push('…');
    }
    if title.is_empty() {
        DEFAULT_SESSION_TITLE.to_string()
    } else {
        title
    }
}

fn build_policy(config: &AppConfig) -> Arc<dyn ToolPolicy> {
    let mut policy = ReadOnlyToolPolicy::empty();
    let issues = mcp_config_issue_map(&config.mcp_servers);
    for server in config.mcp_servers.iter().filter(|server| server.enabled) {
        if issues.contains_key(&mcp_server_config_key(server)) {
            continue;
        }
        policy = apply_server_policy(policy, server);
    }
    Arc::new(policy)
}

fn build_policy_for_server(server: &McpServerConfig) -> Arc<dyn ToolPolicy> {
    let policy = apply_server_policy(ReadOnlyToolPolicy::empty(), server);
    Arc::new(policy)
}

fn apply_server_policy(
    mut policy: ReadOnlyToolPolicy,
    server: &McpServerConfig,
) -> ReadOnlyToolPolicy {
    let server_name = server.name.trim();
    if server_name.is_empty() {
        return policy;
    }
    for tool in &server.allowed_tools {
        let tool_name = tool.trim();
        if tool_name.is_empty() {
            continue;
        }
        let lower_server = server_name.to_ascii_lowercase();
        let lower_tool = tool_name.to_ascii_lowercase();
        policy = match (lower_server.as_str(), lower_tool.as_str()) {
            ("magpie", "web_search") => policy.with_tool_schema(
                server_name,
                tool_name,
                serde_json::json!({
                    "type": "object",
                    "properties": {
                        "query": {"type": "string", "minLength": 1},
                        "max_results": {"type": "integer", "minimum": 1, "maximum": 50}
                    },
                    "required": ["query"],
                    "additionalProperties": true
                }),
            ),
            ("magpie", "web_fetch") => policy.with_tool_schema(
                server_name,
                tool_name,
                serde_json::json!({
                    "type": "object",
                    "properties": {
                        "url": {"type": "string", "minLength": 1}
                    },
                    "required": ["url"],
                    "additionalProperties": true
                }),
            ),
            _ => policy.with_tool(server_name, tool_name),
        };
    }
    policy
}

/// Staged MCP draft shared by save and test paths. Never derives Debug so env
/// plaintext or tokens cannot leak into logs or panic output.
struct StagedMcpServer {
    server: McpServerConfig,
    env_values: Vec<(String, String)>,
    bearer_token: Option<String>,
    execution_fingerprint: Option<String>,
    credential_writes: Vec<(String, String)>,
    cleanup_candidates: Vec<String>,
}

fn default_mcp_view() -> McpView {
    McpView {
        configured: false,
        enabled: true,
        server_name: DEFAULT_MCP_SERVER_NAME.to_string(),
        transport: McpTransportKind::Http,
        endpoint: String::new(),
        has_token: false,
        command: String::new(),
        args: Vec::new(),
        cwd: String::new(),
        env: Vec::new(),
        allowed_tools: DEFAULT_MCP_ALLOWED_TOOLS
            .iter()
            .map(|tool| (*tool).to_string())
            .collect(),
        trusted: true,
        status: McpStateView::NotConfigured,
    }
}

fn load_mcp_trust_map(store: &Store) -> HashMap<String, String> {
    store
        .get_app_state(MCP_TRUST_STORE_KEY)
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str::<HashMap<String, String>>(&raw).ok())
        .unwrap_or_default()
}

fn view_from_report(report: &metis_agent::ConnectionReport) -> McpStateView {
    match &report.status {
        McpStatus::Connected => McpStateView::Connected {
            tool_count: report.allowed_tools.len(),
            allowed_tools: report.allowed_tools.clone(),
            advertised_count: report.advertised_count,
            missing_whitelist: report.missing_whitelist.clone(),
        },
        McpStatus::Degraded { reason } => McpStateView::Degraded {
            reason: reason.clone(),
            allowed_tools: report.allowed_tools.clone(),
            missing_whitelist: report.missing_whitelist.clone(),
        },
        McpStatus::Disconnected => McpStateView::Disconnected,
    }
}

fn classify_failure(run: &RunState, tool_calls: &[ToolCallRecord]) -> String {
    if tool_calls.iter().any(|call| {
        call.run_id == run.id && matches!(call.phase, ToolPhase::Failed | ToolPhase::Unknown)
    }) {
        return "工具".to_string();
    }
    let message = run
        .error_message
        .as_deref()
        .unwrap_or_default()
        .to_lowercase();
    let connection_hints = [
        "connect",
        "connection",
        "dns",
        "timeout",
        "timed out",
        "超时",
        "网络",
        "连接",
        "401",
        "403",
        "404",
        "429",
        "500",
        "502",
        "503",
        "unauthorized",
        "api key",
        "invalid api",
    ];
    if connection_hints.iter().any(|hint| message.contains(hint)) {
        "连接".to_string()
    } else {
        "模型".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_list_parser_handles_commas_and_whitespace() {
        assert_eq!(
            parse_tool_list("web_search, web_fetch"),
            vec!["web_search", "web_fetch"]
        );
        assert_eq!(
            parse_tool_list("web_search，web_fetch；web_search\nfoo"),
            vec!["web_search", "web_fetch", "foo"]
        );
        assert!(parse_tool_list("  , ").is_empty());
    }

    #[test]
    fn search_hint_only_matches_real_web_search_tool_names() {
        let view = |tools: &[&str]| McpStateView::Connected {
            tool_count: tools.len(),
            allowed_tools: tools.iter().map(|tool| (*tool).to_string()).collect(),
            advertised_count: tools.len(),
            missing_whitelist: Vec::new(),
        };
        assert!(mcp_state_has_search_tool(&view(&["web_search"])));
        assert!(mcp_state_has_search_tool(&view(&["websearch"])));
        assert!(mcp_state_has_search_tool(&view(&["bailian_web_search"])));
        assert!(mcp_state_has_search_tool(&view(&["web_search_exa"])));
        assert!(mcp_state_has_search_tool(&view(&[
            "magpie-web-search__web_search"
        ])));
        assert!(!mcp_state_has_search_tool(&view(&["search_notes"])));
        assert!(!mcp_state_has_search_tool(&view(&["search"])));
        assert!(!mcp_state_has_search_tool(&view(&[
            "magpie-web-search__web_fetch"
        ])));
        assert!(!mcp_state_has_search_tool(&view(&["web_fetch"])));
        assert!(!mcp_state_has_search_tool(&view(&[])));
    }

    #[test]
    fn mcp_endpoint_validation_rejects_userinfo_and_obvious_tokens() {
        let label = "MCP Endpoint URL";
        assert!(validate_mcp_endpoint("http://127.0.0.1:8787/mcp", label).is_ok());
        assert!(
            validate_mcp_endpoint("https://example.com/mcp?api-version=1&mode=stream", label)
                .is_ok()
        );
        for rejected in [
            "https://user:pass@example.com/mcp",
            "https://user@example.com/mcp",
            "http://user:p%40ss@127.0.0.1:8787/mcp",
            "https://example.com/mcp?token=secret",
            "https://example.com/mcp?access_token=secret",
            "https://example.com/mcp?api-key=secret",
            "https://example.com/mcp?key=secret",
            "https://example.com/mcp?auth_token=secret",
            "https://example.com/mcp?x=1#access_token=secret",
            "https://example.com/mcp with space",
            "ftp://example.com/mcp",
            "https:///mcp",
        ] {
            assert!(
                validate_mcp_endpoint(rejected, label).is_err(),
                "expected rejection: {rejected}"
            );
        }
    }

    #[test]
    fn titles_are_derived_from_first_line() {
        assert_eq!(derive_title("你好\n第二行"), "你好");
        assert_eq!(derive_title("   "), DEFAULT_SESSION_TITLE);
        let long = "字".repeat(30);
        let title = derive_title(&long);
        assert_eq!(title.chars().count(), 25);
        assert!(title.ends_with('…'));
    }

    #[test]
    fn prepare_local_asset_path_seeds_soul_and_memory_index() {
        let dir = tempfile::tempdir().expect("temp dir");
        let paths = AppPaths::from_home(dir.path());
        std::fs::create_dir_all(&paths.home_dir).expect("create home");

        let soul = prepare_local_asset_path(&paths, None, &paths.soul_path().display().to_string())
            .expect("prepare SOUL.md");
        assert_eq!(soul, paths.soul_path());
        assert_eq!(
            std::fs::read_to_string(&soul).expect("read SOUL.md"),
            SOUL_TEMPLATE
        );

        let memory = prepare_local_asset_path(
            &paths,
            None,
            &paths.memory_index_path().display().to_string(),
        )
        .expect("prepare MEMORY.md");
        assert!(memory.is_file());
        assert!(paths.memory_dir().is_dir());

        let skills =
            prepare_local_asset_path(&paths, None, &paths.skills_dir().display().to_string())
                .expect("prepare skills dir");
        assert!(skills.is_dir());
        assert!(prepare_local_asset_path(&paths, None, "   ").is_err());
    }

    fn open_test_backend() -> (
        tempfile::TempDir,
        Backend,
        tokio::sync::mpsc::UnboundedReceiver<BackendEvent>,
    ) {
        let dir = tempfile::tempdir().expect("temp dir");
        let paths = AppPaths::from_home(dir.path());
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let backend = Backend::open_with_shared_skills_dir(
            paths,
            None,
            Arc::new(crate::credentials::MemoryCredentialStore::new()),
            tx,
        )
        .expect("open backend");
        (dir, backend, rx)
    }

    #[tokio::test]
    async fn memory_skills_cache_reuses_only_unchanged_ui_data() {
        let (_dir, backend, mut rx) = open_test_backend();
        let root = backend.paths().skills_dir().join("cache-check");
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("SKILL.md");
        std::fs::write(&file, "---\nname: cache-check\ndescription: old\n---").unwrap();
        let first = backend.inner.memory_skills(false);
        assert!(Arc::ptr_eq(&first, &backend.inner.memory_skills(false)));
        std::fs::write(&file, "---\nname: cache-check\ndescription: changed\n---").unwrap();
        let changed = backend.inner.memory_skills(false);
        assert!(!Arc::ptr_eq(&first, &changed));
        assert!(
            changed
                .view
                .skills
                .iter()
                .any(|s| s.description == "changed")
        );
        std::fs::write(backend.paths().soul_path(), "# Test soul").unwrap();
        assert!(backend.snapshot().memory_skills.has_soul);
        let current = backend.inner.memory_skills(false);
        assert!(!Arc::ptr_eq(&current, &backend.inner.memory_skills(true)));
        let refreshed = backend.refresh_memory_skills();
        let BackendEvent::Snapshot(snapshot) = rx.try_recv().unwrap() else {
            panic!("expected snapshot")
        };
        assert_eq!(snapshot.memory_skills, refreshed);
        assert!(rx.try_recv().is_err());
        std::fs::remove_file(file).unwrap();
        assert!(
            !backend
                .snapshot()
                .memory_skills
                .skills
                .iter()
                .any(|s| s.name == "cache-check")
        );
    }

    #[tokio::test]
    async fn set_skill_enabled_persists_and_filters_menus_and_prompt() {
        let dir = tempfile::tempdir().expect("temp dir");
        let paths = AppPaths::from_home(dir.path());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let root = paths.skills_dir().join("pdf-tools");
        std::fs::create_dir_all(root.join("references")).unwrap();
        std::fs::write(
            root.join("SKILL.md"),
            "---\nname: pdf-tools\ndescription: Extract PDF tables\nversion: \"1.2.0\"\nallowed-tools: \"Read, Bash\"\n---\n",
        )
        .unwrap();
        let shared_root = paths.home_dir.join("shared-skills");
        let shared_skill_dir = shared_root.join("docx");
        std::fs::create_dir_all(&shared_skill_dir).unwrap();
        std::fs::write(
            shared_skill_dir.join("SKILL.md"),
            "---\nname: docx\ndescription: Word docs\n---\n",
        )
        .unwrap();

        let backend = Backend::open_with_shared_skills_dir(
            paths,
            Some(shared_root.clone()),
            Arc::new(crate::credentials::MemoryCredentialStore::new()),
            tx,
        )
        .unwrap();

        let initial = backend.refresh_memory_skills();
        let pdf = initial
            .skills
            .iter()
            .find(|s| s.name == "pdf-tools")
            .unwrap();
        assert!(pdf.enabled);
        assert_eq!(pdf.version.as_deref(), Some("1.2.0"));
        assert_eq!(pdf.allowed_tools.as_deref(), Some("Read, Bash"));
        assert!(pdf.has_references);
        assert!(!pdf.has_templates);
        assert!(!pdf.has_scripts);
        assert_eq!(pdf.skill_dir, root.display().to_string());
        while rx.try_recv().is_ok() {}

        let message = backend
            .set_skill_enabled("  PDF-TOOLS ".to_string(), false)
            .unwrap();
        assert_eq!(message, "已停用技能「PDF-TOOLS」");
        let mut saw_snapshot = false;
        while let Ok(event) = rx.try_recv() {
            if let BackendEvent::Snapshot(snapshot) = event {
                let pdf = snapshot
                    .memory_skills
                    .skills
                    .iter()
                    .find(|s| s.name == "pdf-tools")
                    .unwrap();
                assert!(!pdf.enabled);
                saw_snapshot = true;
            }
        }
        assert!(saw_snapshot, "expected snapshot event after toggling skill");
        let persisted = ConfigStore::from_paths(backend.paths()).load().unwrap();
        assert_eq!(persisted.disabled_skills, vec!["PDF-TOOLS".to_string()]);
        assert!(persisted.is_skill_disabled("pdf-tools"));

        // Repeated disable does not duplicate entries.
        backend
            .set_skill_enabled("pdf-tools".to_string(), false)
            .unwrap();
        assert_eq!(
            ConfigStore::from_paths(backend.paths())
                .load()
                .unwrap()
                .disabled_skills
                .len(),
            1
        );

        let snap = backend.snapshot();
        let pdf_item = snap
            .memory_skills
            .skills
            .iter()
            .find(|s| s.name == "pdf-tools")
            .unwrap();
        assert!(!pdf_item.enabled);
        assert!(
            snap.memory_skills
                .skills
                .iter()
                .find(|s| s.name == "docx")
                .unwrap()
                .enabled
        );
        assert!(parse_skill_invocation("/pdf-tools tables", &snap.memory_skills.skills).is_none());

        let catalog = SkillCatalog::discover_for_paths(backend.paths(), Some(&shared_root));
        let prompt = build_chat_system_prompt(
            backend.paths(),
            &catalog.excluding_disabled(&persisted.disabled_skills),
            persisted.access_mode,
            false,
            persisted.resolved_active_model().as_ref(),
        );
        assert!(!prompt.contains("- pdf-tools ("));
        assert!(prompt.contains("- docx (shared)"));

        // SharedAgents skill disable also reflects in snapshot enabled flags.
        backend
            .set_skill_enabled("docx".to_string(), false)
            .unwrap();
        let snap = backend.snapshot();
        assert!(
            !snap
                .memory_skills
                .skills
                .iter()
                .find(|s| s.name == "docx")
                .unwrap()
                .enabled
        );

        assert_eq!(
            backend
                .set_skill_enabled("Pdf-Tools".to_string(), true)
                .unwrap(),
            "已启用技能「Pdf-Tools」"
        );
        let reloaded = ConfigStore::from_paths(backend.paths()).load().unwrap();
        assert_eq!(reloaded.disabled_skills, vec!["docx".to_string()]);
        assert!(
            parse_skill_invocation(
                "/pdf-tools tables",
                &backend.snapshot().memory_skills.skills
            )
            .is_some()
        );

        assert_eq!(
            backend
                .set_skill_enabled("   ".to_string(), false)
                .unwrap_err(),
            "未指定技能名称"
        );
    }

    #[tokio::test]
    async fn cached_memory_skills_invalidates_on_disabled_and_journal_changes() {
        let (_dir, backend, _rx) = open_test_backend();
        let paths = backend.paths().clone();
        MemoryStore::new(paths.clone()).ensure_layout().unwrap();

        let first = backend.inner.memory_skills(false);
        assert!(Arc::ptr_eq(&first, &backend.inner.memory_skills(false)));
        assert!(!first.current(&["alpha".to_string()]));
        assert!(first.current(&first.disabled_skills));

        // Changing config.disabled_skills invalidates without relying on TTL.
        let mut next_cfg = backend.config();
        next_cfg.disabled_skills = vec!["changed-skill".to_string()];
        *lock(&backend.inner.config) = next_cfg;
        let after_disabled = backend.inner.memory_skills(false);
        assert!(!Arc::ptr_eq(&first, &after_disabled));

        // Adding a journal file updates memory/journal stamp and journal_files.
        std::thread::sleep(Duration::from_millis(30));
        let journal_file = paths.memory_journal_dir().join("2027-01.md");
        std::fs::write(&journal_file, "# Journal\n").unwrap();
        let after_journal = backend.inner.memory_skills(false);
        assert!(!Arc::ptr_eq(&after_disabled, &after_journal));
        assert!(
            after_journal
                .view
                .journal_files
                .contains(&"2027-01.md".to_string())
        );
        assert_eq!(
            after_journal.view.memory_journal_dir,
            paths.memory_journal_dir().display().to_string()
        );
    }

    #[test]
    fn prepare_local_asset_path_enforces_boundaries_and_seeds_allowed_paths() {
        let dir = tempfile::tempdir().expect("temp dir");
        let paths = AppPaths::from_home(dir.path());
        std::fs::create_dir_all(&paths.home_dir).unwrap();
        let shared_dir = dir.path().join("shared-skills");
        let skill_dir = paths.skills_dir().join("demo-skill");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(skill_dir.join("SKILL.md"), "---\nname: demo\n---\n").unwrap();
        std::fs::create_dir_all(shared_dir.join("shared-skill")).unwrap();
        std::fs::write(
            shared_dir.join("shared-skill/SKILL.md"),
            "---\nname: shared\n---\n",
        )
        .unwrap();

        let shared_ref = Some(shared_dir.as_path());
        let ok_cases = [
            paths.soul_path(),
            paths.memory_index_path(),
            paths.memory_dir(),
            paths.memory_journal_dir(),
            paths.memory_dir().join("topic.md"),
            paths.memory_journal_dir().join("2027-01.md"),
            paths.skills_dir(),
            skill_dir.clone(),
            skill_dir.join("SKILL.md"),
            shared_dir.clone(),
            shared_dir.join("shared-skill"),
            shared_dir.join("shared-skill/SKILL.md"),
        ];
        for allowed in ok_cases {
            let prepared =
                prepare_local_asset_path(&paths, shared_ref, &allowed.display().to_string());
            assert!(prepared.is_ok(), "expected allowed: {}", allowed.display());
        }
        assert!(paths.memory_journal_dir().is_dir());
        assert!(paths.soul_path().is_file());
        assert!(paths.memory_index_path().is_file());

        let rejected = [
            paths.config_path().display().to_string(),
            paths.data_dir.join("metis.db").display().to_string(),
            paths
                .data_dir
                .join("memory-history.json")
                .display()
                .to_string(),
            paths.home_dir.display().to_string(),
            paths.home_dir.join("../outside.txt").display().to_string(),
            paths
                .memory_dir()
                .join("../config.toml")
                .display()
                .to_string(),
            paths
                .memory_dir()
                .join("journal/../../config.toml")
                .display()
                .to_string(),
            paths
                .skills_dir()
                .join("../memory/../config.toml")
                .display()
                .to_string(),
            paths
                .skills_dir()
                .join("../../config.toml")
                .display()
                .to_string(),
        ];
        for bad in rejected {
            assert!(
                prepare_local_asset_path(&paths, shared_ref, &bad).is_err(),
                "expected rejection: {bad}"
            );
        }

        // Symlink inside memory/ pointing at config.toml or data_dir is rejected.
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            std::fs::create_dir_all(paths.data_dir.clone()).unwrap();
            let link = paths.memory_dir().join("evil-link");
            symlink(&paths.config_path(), &link).unwrap();
            assert!(
                prepare_local_asset_path(&paths, shared_ref, &link.display().to_string()).is_err()
            );
        }
    }

    fn link_dir_platform(target: &Path, link: &Path) -> bool {
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(target, link).is_ok() {
                return true;
            }
            // Directory junctions work without SeCreateSymbolicLinkPrivilege.
            std::process::Command::new("cmd")
                .args(["/c", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|status| status.success())
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).is_ok()
        }
        #[cfg(not(any(windows, unix)))]
        {
            let _ = (target, link);
            false
        }
    }

    fn link_file_platform(target: &Path, link: &Path) -> bool {
        #[cfg(windows)]
        {
            std::os::windows::fs::symlink_file(target, link).is_ok()
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).is_ok()
        }
        #[cfg(not(any(windows, unix)))]
        {
            let _ = (target, link);
            false
        }
    }

    #[test]
    fn asset_path_platform_helpers_and_case_variant_rejection() {
        assert!(path_eq_platform(
            Path::new("alpha/beta/c.txt"),
            Path::new("alpha/beta/./c.txt")
        ));
        assert!(path_starts_with_platform(
            Path::new("alpha/beta/c.txt"),
            Path::new("alpha")
        ));
        assert!(!path_starts_with_platform(
            Path::new("alpha-beta/c.txt"),
            Path::new("alpha")
        ));

        #[cfg(windows)]
        {
            assert!(path_eq_platform(
                Path::new(r"C:\Users\Metis\CONFIG.TOML"),
                Path::new(r"c:\users\metis\config.toml")
            ));
            assert!(path_starts_with_platform(
                Path::new(r"C:\Users\Metis\DATA\metis.db"),
                Path::new(r"c:\users\metis\data")
            ));
            assert!(!path_starts_with_platform(
                Path::new(r"C:\Users\Metis\data2\metis.db"),
                Path::new(r"C:\Users\Metis\data")
            ));
        }
        #[cfg(not(windows))]
        {
            assert!(!path_eq_platform(
                Path::new("/tmp/METIS"),
                Path::new("/tmp/metis")
            ));
            assert!(!path_starts_with_platform(
                Path::new("/tmp/METIS/db"),
                Path::new("/tmp/metis")
            ));
        }

        let dir = tempfile::tempdir().expect("temp dir");
        let paths = AppPaths::from_home(dir.path());
        std::fs::create_dir_all(&paths.data_dir).unwrap();
        std::fs::write(paths.config_path(), "# config\n").unwrap();

        for denied in [
            paths.home_dir.join("CONFIG.TOML"),
            paths.home_dir.join("Config.Toml"),
            paths.home_dir.join("DaTa"),
            paths.data_dir.join("METIS.DB"),
            paths.home_dir.join("DATA").join("memory-history.json"),
        ] {
            let result = prepare_local_asset_path(&paths, None, &denied.display().to_string());
            assert!(result.is_err(), "expected rejection: {}", denied.display());
            #[cfg(windows)]
            assert!(
                result
                    .unwrap_err()
                    .contains("禁止打开配置文件或运行数据目录"),
                "expected hard-deny rejection on Windows"
            );
        }
    }

    #[test]
    fn prepare_local_asset_path_allows_linked_skills_but_rejects_escapes() {
        let dir = tempfile::tempdir().expect("temp dir");
        let paths = AppPaths::from_home(dir.path());
        std::fs::create_dir_all(&paths.data_dir).unwrap();
        std::fs::write(paths.config_path(), "theme = 'obsidian'\n").unwrap();
        let shared_dir = dir.path().join("shared-skills");
        std::fs::create_dir_all(&shared_dir).unwrap();
        let external_store = dir.path().join("external-store");

        let good_store = external_store.join("linked-skill");
        std::fs::create_dir_all(&good_store).unwrap();
        std::fs::write(
            good_store.join("SKILL.md"),
            "---\nname: linked-skill\ndescription: Linked via store\n---\n",
        )
        .unwrap();
        let good_link = shared_dir.join("linked-skill");
        if !link_dir_platform(&good_store, &good_link) {
            eprintln!("skipping linked-skill assertions: directory linking unavailable");
        } else {
            let catalog = SkillCatalog::discover_for_paths(&paths, Some(&shared_dir));
            let entry = catalog
                .skills
                .iter()
                .find(|skill| skill.name == "linked-skill")
                .expect("linked skill must be discovered");
            assert_eq!(entry.skill_dir, good_link);
            assert!(
                !canonicalize_asset_path(&entry.skill_dir)
                    .starts_with(canonicalize_asset_path(&shared_dir)),
                "skill symlink must resolve outside shared_skills_dir"
            );

            for allowed in [
                good_link.clone(),
                good_link.join("SKILL.md"),
                entry.skill_dir.clone(),
                entry.skill_file.clone(),
            ] {
                assert!(
                    prepare_local_asset_path(
                        &paths,
                        Some(&shared_dir),
                        &allowed.display().to_string()
                    )
                    .is_ok(),
                    "expected linked skill asset allowed: {}",
                    allowed.display()
                );
            }
        }

        // A discovered skill directory symlinked/junctioned directly to `data_dir`
        // (with a SKILL.md so discovery sees it) must still hit the hard deny.
        std::fs::write(
            paths.data_dir.join("SKILL.md"),
            "---\nname: evil-data\ndescription: Should never open\n---\n",
        )
        .unwrap();
        let evil_data_link = shared_dir.join("evil-data");
        if link_dir_platform(&paths.data_dir, &evil_data_link) {
            let catalog = SkillCatalog::discover_for_paths(&paths, Some(&shared_dir));
            assert!(catalog.skills.iter().any(|s| s.name == "evil-data"));
            for denied in [
                evil_data_link.clone(),
                evil_data_link.join("SKILL.md"),
                evil_data_link.join("metis.db"),
            ] {
                let result = prepare_local_asset_path(
                    &paths,
                    Some(&shared_dir),
                    &denied.display().to_string(),
                );
                assert!(
                    result.is_err(),
                    "skill link to data_dir must be rejected: {}",
                    denied.display()
                );
            }
        }

        // A skill whose SKILL.md is a symlink to `config.toml` must be rejected.
        let evil_cfg_skill = shared_dir.join("evil-cfg");
        std::fs::create_dir_all(&evil_cfg_skill).unwrap();
        let evil_cfg_md = evil_cfg_skill.join("SKILL.md");
        if link_file_platform(&paths.config_path(), &evil_cfg_md) {
            let catalog = SkillCatalog::discover_for_paths(&paths, Some(&shared_dir));
            assert!(catalog.skills.iter().any(|s| s.name == "evil-cfg"));
            assert!(
                prepare_local_asset_path(
                    &paths,
                    Some(&shared_dir),
                    &evil_cfg_md.display().to_string()
                )
                .is_err(),
                "SKILL.md symlink to config.toml must be rejected"
            );
        }

        // A junction/symlink pointing to `home_dir` itself (broad ancestor of
        // protected paths) must not be allowed through even with a SKILL.md.
        std::fs::write(
            paths.home_dir.join("SKILL.md"),
            "---\nname: evil-home\ndescription: Home root\n---\n",
        )
        .unwrap();
        let home_link = shared_dir.join("home-root");
        if link_dir_platform(&paths.home_dir, &home_link) {
            assert!(
                prepare_local_asset_path(
                    &paths,
                    Some(&shared_dir),
                    &home_link.display().to_string()
                )
                .is_err(),
                "link resolving to home_dir must be rejected"
            );
        }

        // Symlinks inside memory/ escaping to external files (or SOUL.md) stay rejected.
        let outside_file = dir.path().join("outside-memory.md");
        std::fs::write(&outside_file, "outside secret\n").unwrap();
        std::fs::create_dir_all(paths.memory_dir()).unwrap();
        let mem_link = paths.memory_dir().join("escape.md");
        if link_file_platform(&outside_file, &mem_link) {
            assert!(
                prepare_local_asset_path(
                    &paths,
                    Some(&shared_dir),
                    &mem_link.display().to_string()
                )
                .is_err(),
                "memory symlink escaping outside memory/ must be rejected"
            );
        }
        let soul_link = paths.memory_dir().join("soul-link.md");
        std::fs::write(paths.soul_path(), "# Soul\n").unwrap();
        if link_file_platform(&paths.soul_path(), &soul_link) {
            assert!(
                prepare_local_asset_path(
                    &paths,
                    Some(&shared_dir),
                    &soul_link.display().to_string()
                )
                .is_err(),
                "memory symlink pointing to SOUL.md must be rejected"
            );
        }
    }

    fn ts_at(offset_secs: i64) -> DateTime<Utc> {
        // Keep all fixture timestamps safely in the future so `save_draft`
        // (which touches the session with `Utc::now()`) cannot reorder them.
        Utc::now() + chrono::Duration::hours(1) + chrono::Duration::seconds(offset_secs)
    }

    fn assistant_content(store: &Store, session_id: &str) -> String {
        store
            .list_messages(session_id)
            .expect("list messages")
            .into_iter()
            .find(|message| message.role == MessageRole::Assistant)
            .map(|message| message.content)
            .unwrap_or_default()
    }

    #[tokio::test]
    async fn cached_snapshot_matches_store_after_edits_switches_queues_and_external_writes() {
        let (_dir, backend, _rx) = open_test_backend();
        let first = backend.new_session().unwrap();
        let second = backend.new_session().unwrap();
        let inner = &backend.inner;
        let store = &inner.store;
        let check = || {
            let snap = backend.snapshot();
            assert_eq!(snap.sessions, backend.search_sessions("").unwrap());
            let current = snap.current.unwrap();
            assert_eq!(current.messages, store.list_messages(&current.id).unwrap());
            assert_eq!(current.runs, store.list_runs(&current.id).unwrap());
            assert_eq!(current.latest_run.as_ref(), current.runs.last());
            current
        };
        let time = ts_at(0);
        for id in [&first.id, &second.id] {
            store
                .append_message(&ChatMessage {
                    id: format!("m-{id}"),
                    session_id: id.clone(),
                    role: MessageRole::Assistant,
                    content: format!("text-{id}"),
                    sources: vec![],
                    format_version: 1,
                    provider_metadata: None,
                    created_at: time,
                    attachments: Vec::new(),
                })
                .unwrap();
        }
        let mut run = RunState::with_id("r", &second.id, time);
        run.status = RunStatus::Succeeded;
        store.upsert_run(&run).unwrap();
        let before = check();
        store
            .update_message(&format!("m-{}", second.id), "new body", &[])
            .unwrap();
        run.status = RunStatus::Failed;
        run.error_message = Some("failed".into());
        store.upsert_run(&run).unwrap();
        let changed = check();
        assert_ne!(before.messages, changed.messages);
        assert_eq!(changed.failure_reason.as_deref(), Some("failed"));
        backend
            .save_scroll_anchor(&second.id, Some("35".into()))
            .unwrap();
        assert_eq!(check().scroll_anchor.as_deref(), Some("35"));
        let item = inner
            .coordinator
            .enqueue_message(&first.id, "queued")
            .unwrap();
        assert_eq!(
            backend
                .snapshot()
                .sessions
                .iter()
                .find(|s| s.id == first.id)
                .unwrap()
                .queue_len,
            1
        );
        inner
            .coordinator
            .delete_queued_message(&first.id, &item.id)
            .unwrap();
        backend.switch_session(&first.id).unwrap();
        assert_eq!(check().id, first.id);
        let external = Store::open(backend.paths().database_path()).unwrap();
        external
            .update_message(&format!("m-{}", first.id), "outside", &[])
            .unwrap();
        external
            .update_session_title(&second.id, "changed elsewhere")
            .unwrap();
        assert_eq!(check().messages[0].content, "outside");
        backend.clear_history().unwrap();
        let cleared = backend.snapshot();
        assert!(cleared.sessions.is_empty() && cleared.current.is_none());
        let cache = lock(&inner.history);
        assert!(cache.messages.is_none() && cache.runs.is_none());
    }

    #[tokio::test]
    async fn session_summaries_keep_order_status_queue_snippet_and_trimmed_draft_semantics() {
        let (_dir, backend, _rx) = open_test_backend();
        let inner = &backend.inner;
        let t0 = ts_at(0);
        let t1 = ts_at(3600);
        let t2 = ts_at(7200);

        let older = SessionInfo::with_id("older", "Older", t0);
        let newer = SessionInfo::with_id("newer", "Newer", t1);
        let latest = SessionInfo::with_id("latest", "Latest", t2);
        for session in [&older, &newer, &latest] {
            inner.store.insert_session(session).expect("insert session");
            inner.coordinator.register_session(session.clone());
        }

        // Draft presence: Unicode whitespace follows Rust `trim`, real content counts.
        inner
            .store
            .save_draft(&latest.id, "\u{3000}\t\u{00a0}")
            .expect("unicode whitespace draft");
        inner
            .store
            .save_draft(&newer.id, " real draft ")
            .expect("real draft");
        inner
            .store
            .save_draft(&older.id, "   ")
            .expect("blank draft");

        // Latest run status follows (created_at ASC, id ASC).last() ordering.
        let mut old_failed = RunState::with_id("r-old-1", &older.id, t0);
        old_failed.status = RunStatus::Failed;
        inner.store.upsert_run(&old_failed).expect("upsert old run");
        let mut old_ok = RunState::with_id("r-old-2", &older.id, t0);
        old_ok.status = RunStatus::Succeeded;
        inner.store.upsert_run(&old_ok).expect("upsert old run");
        let mut new_failed = RunState::with_id("r-new", &newer.id, t1);
        new_failed.status = RunStatus::Failed;
        inner.store.upsert_run(&new_failed).expect("upsert new run");

        let body = format!("{}\n{}", "a".repeat(50), "b".repeat(50));
        inner
            .store
            .append_message(&ChatMessage {
                id: "m-latest".to_string(),
                session_id: latest.id.clone(),
                role: MessageRole::Assistant,
                content: body,
                sources: Vec::new(),
                format_version: CURRENT_MESSAGE_FORMAT_VERSION,
                provider_metadata: None,
                created_at: t2,
                attachments: Vec::new(),
            })
            .expect("append message");

        inner
            .coordinator
            .restore_queue(
                &newer.id,
                QueueState::Paused,
                vec![
                    QueuedMessage {
                        id: "q-1".to_string(),
                        session_id: newer.id.clone(),
                        position: 0,
                        content: "first".to_string(),
                        created_at: t1,
                    },
                    QueuedMessage {
                        id: "q-2".to_string(),
                        session_id: newer.id.clone(),
                        position: 1,
                        content: "second".to_string(),
                        created_at: t1,
                    },
                ],
            )
            .expect("restore queue");

        let hits = backend.search_sessions("").expect("search all");
        let ids: Vec<&str> = hits.iter().map(|hit| hit.id.as_str()).collect();
        assert_eq!(ids, vec!["latest", "newer", "older"]);

        assert_eq!(hits[0].status, None);
        assert!(!hits[0].has_draft);
        assert_eq!(hits[0].queue_len, 0);
        assert_eq!(hits[0].summary.chars().count(), 80);
        assert!(!hits[0].summary.contains('\n'));
        assert!(hits[0].summary.starts_with(&"a".repeat(50)));
        assert!(hits[0].summary.ends_with(&"b".repeat(29)));

        assert_eq!(hits[1].status, Some(RunStatus::Failed));
        assert!(hits[1].has_draft);
        assert_eq!(hits[1].queue_len, 2);

        assert_eq!(hits[2].status, Some(RunStatus::Succeeded));
        assert!(!hits[2].has_draft);
        assert_eq!(hits[2].queue_len, 0);
        assert_eq!(hits[2].summary, "");

        // Query filtering and literal wildcard matching stay intact.
        let filtered = backend.search_sessions("aaaa").expect("search body");
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].id, "latest");
        assert!(backend.search_sessions("%").expect("literal %").is_empty());

        // Snapshot sessions share the same batched summary projection.
        let snapshot = backend.snapshot();
        assert_eq!(
            snapshot
                .sessions
                .iter()
                .map(|session| session.id.as_str())
                .collect::<Vec<_>>(),
            vec!["latest", "newer", "older"]
        );
        assert_eq!(snapshot.sessions, hits);
    }

    #[tokio::test]
    async fn streaming_deltas_are_batched_while_non_text_and_terminal_states_persist_immediately() {
        let (_dir, backend, mut rx) = open_test_backend();
        let inner = backend.inner.clone();
        let session = SessionInfo::with_id("s-stream", "stream", Utc::now());
        inner
            .store
            .insert_session(&session)
            .expect("insert session");
        inner.coordinator.register_session(session.clone());
        let run = inner.coordinator.start_run(&session.id).expect("start run");
        let assistant = ChatMessage {
            id: format!("assistant-{}", run.id),
            session_id: session.id.clone(),
            role: MessageRole::Assistant,
            content: String::new(),
            sources: Vec::new(),
            format_version: CURRENT_MESSAGE_FORMAT_VERSION,
            provider_metadata: Some(serde_json::json!({ "run_id": run.id })),
            created_at: run.created_at,
            attachments: Vec::new(),
        };
        inner
            .store
            .append_message(&assistant)
            .expect("append assistant placeholder");
        inner.store.upsert_run(&run).expect("upsert initial run");
        let buffer = Arc::new(Mutex::new(RunBuffer {
            assistant_message_id: assistant.id.clone(),
            persisted_run: Some(run.clone()),
            ..RunBuffer::default()
        }));

        let event = |seq: u64, kind: AppEventKind| AppEvent {
            session_id: session.id.clone(),
            run_id: run.id.clone(),
            seq,
            timestamp: Utc::now(),
            kind,
        };

        // RunStarted is non-text and must be persisted right away.
        inner.process_agent_event(
            &session.id,
            &run.id,
            &buffer,
            event(1, AppEventKind::RunStarted),
        );
        let persisted = inner.store.get_run(&run.id).unwrap().unwrap();
        assert_eq!(persisted.last_seq, 1);

        // TextDelta events stay in memory and are forwarded as UI events only.
        inner.process_agent_event(
            &session.id,
            &run.id,
            &buffer,
            event(
                2,
                AppEventKind::TextDelta {
                    delta: "你".into()
                },
            ),
        );
        inner.process_agent_event(
            &session.id,
            &run.id,
            &buffer,
            event(
                3,
                AppEventKind::TextDelta {
                    delta: "好".into()
                },
            ),
        );
        let persisted = inner.store.get_run(&run.id).unwrap().unwrap();
        assert_eq!(
            persisted.last_seq, 1,
            "text deltas must not persist run progress"
        );
        assert_eq!(assistant_content(&inner.store, &session.id), "");

        // A periodic flush writes both the coalesced body and run progress.
        inner.flush_run_buffer(&run.id, &buffer);
        let persisted = inner.store.get_run(&run.id).unwrap().unwrap();
        assert_eq!(persisted.last_seq, 3);
        assert_eq!(assistant_content(&inner.store, &session.id), "你好");

        // Tool state is persisted immediately, including buffered text.
        inner.process_agent_event(
            &session.id,
            &run.id,
            &buffer,
            event(
                4,
                AppEventKind::ToolRequested {
                    tool_call_id: "tool-1".into(),
                    server_name: "builtin".into(),
                    tool_name: "read_file".into(),
                    redacted_args: "{}".into(),
                },
            ),
        );
        let persisted = inner.store.get_run(&run.id).unwrap().unwrap();
        assert_eq!(persisted.last_seq, 4);
        assert_eq!(
            inner
                .store
                .get_tool_call("tool-1")
                .unwrap()
                .expect("tool call")
                .phase,
            ToolPhase::NotDispatched
        );

        inner.process_agent_event(
            &session.id,
            &run.id,
            &buffer,
            event(5, AppEventKind::TextDelta { delta: "!".into() }),
        );
        let persisted = inner.store.get_run(&run.id).unwrap().unwrap();
        assert_eq!(persisted.last_seq, 4);
        assert_eq!(assistant_content(&inner.store, &session.id), "你好");

        // Approval state and pending text flush immediately.
        inner.process_agent_event(
            &session.id,
            &run.id,
            &buffer,
            event(
                6,
                AppEventKind::ToolApprovalRequired {
                    tool_call_id: "tool-1".into(),
                    server_name: "builtin".into(),
                    tool_name: "read_file".into(),
                    summary: "confirm".into(),
                },
            ),
        );
        let persisted = inner.store.get_run(&run.id).unwrap().unwrap();
        assert_eq!(persisted.last_seq, 6);
        assert_eq!(persisted.status, RunStatus::WaitingApproval);
        assert_eq!(assistant_content(&inner.store, &session.id), "你好!");

        inner.process_agent_event(
            &session.id,
            &run.id,
            &buffer,
            event(7, AppEventKind::TextDelta { delta: "?".into() }),
        );
        inner.process_agent_event(
            &session.id,
            &run.id,
            &buffer,
            event(
                8,
                AppEventKind::RunFinished {
                    status: RunStatus::Failed,
                    message: Some("boom".into()),
                },
            ),
        );
        let persisted = inner.store.get_run(&run.id).unwrap().unwrap();
        assert_eq!(persisted.last_seq, 8);
        assert_eq!(persisted.status, RunStatus::Failed);
        assert_eq!(assistant_content(&inner.store, &session.id), "你好!?");

        // A late flush must never resurrect progress over the terminal status.
        inner.flush_run_buffer(&run.id, &buffer);
        let persisted_after = inner.store.get_run(&run.id).unwrap().unwrap();
        assert_eq!(persisted_after.status, RunStatus::Failed);
        assert_eq!(persisted_after.last_seq, 8);
        assert_eq!(assistant_content(&inner.store, &session.id), "你好!?");

        // Every delta was still forwarded to the UI as an App event.
        let mut deltas = String::new();
        let mut snapshots = 0usize;
        while let Ok(event) = rx.try_recv() {
            match event {
                BackendEvent::App(AppEvent {
                    kind: AppEventKind::TextDelta { delta },
                    ..
                }) => deltas.push_str(&delta),
                BackendEvent::Snapshot(_) => snapshots += 1,
                _ => {}
            }
        }
        assert_eq!(deltas, "你好!?");
        assert_eq!(snapshots, 3, "non-text events still emit snapshots");
    }

    #[tokio::test]
    async fn finalize_error_persists_empty_message_sources_and_terminal_state_once() {
        let (_dir, backend, _rx) = open_test_backend();
        let inner = backend.inner.clone();
        let session = SessionInfo::with_id("s-finalize", "finalize", Utc::now());
        inner
            .store
            .insert_session(&session)
            .expect("insert session");
        inner.coordinator.register_session(session.clone());
        let run = inner.coordinator.start_run(&session.id).expect("start run");
        let assistant = ChatMessage {
            id: format!("assistant-{}", run.id),
            session_id: session.id.clone(),
            role: MessageRole::Assistant,
            content: String::new(),
            sources: Vec::new(),
            format_version: CURRENT_MESSAGE_FORMAT_VERSION,
            provider_metadata: Some(serde_json::json!({ "run_id": run.id })),
            created_at: run.created_at,
            attachments: Vec::new(),
        };
        inner
            .store
            .append_message(&assistant)
            .expect("append assistant placeholder");
        inner.store.upsert_run(&run).expect("upsert initial run");
        let buffer = Arc::new(Mutex::new(RunBuffer {
            assistant_message_id: assistant.id.clone(),
            persisted_run: Some(run.clone()),
            ..RunBuffer::default()
        }));
        let provider = ProviderConfig::new("http://127.0.0.1:9", "mock-model", "mock-key")
            .expect("provider config");
        let policy: Arc<dyn ToolPolicy> = Arc::new(ReadOnlyToolPolicy::empty());
        let adapter = Arc::new(AgentAdapter::new(AdapterConfig::new(provider, policy)));
        {
            let mut runtime = lock(&inner.runtime);
            runtime.active_runs.insert(
                session.id.clone(),
                Arc::new(ActiveRun {
                    run_id: run.id.clone(),
                    adapter,
                    buffer: buffer.clone(),
                    cancel_flag: Arc::new(AtomicBool::new(false)),
                    cancel_notify: Arc::new(Notify::new()),
                }),
            );
        }

        let event = |seq: u64, kind: AppEventKind| AppEvent {
            session_id: session.id.clone(),
            run_id: run.id.clone(),
            seq,
            timestamp: Utc::now(),
            kind,
        };
        let source = |title: &str, url: &str| SourceLink {
            title: title.to_string(),
            url: url.to_string(),
            snippet: None,
            provider: None,
        };
        inner.process_agent_event(
            &session.id,
            &run.id,
            &buffer,
            event(1, AppEventKind::RunStarted),
        );
        inner.process_agent_event(
            &session.id,
            &run.id,
            &buffer,
            event(
                2,
                AppEventKind::SourcesAttached {
                    sources: vec![source("A", "https://a.example")],
                },
            ),
        );
        // Same-length replacement must still be persisted (not just a length diff).
        inner.process_agent_event(
            &session.id,
            &run.id,
            &buffer,
            event(
                3,
                AppEventKind::SourcesAttached {
                    sources: vec![source("B", "https://b.example")],
                },
            ),
        );
        let assistant_row = |store: &Store| {
            store
                .list_messages(&session.id)
                .expect("list messages")
                .into_iter()
                .find(|message| message.role == MessageRole::Assistant)
                .expect("assistant row")
        };
        let row = assistant_row(&inner.store);
        assert_eq!(row.content, "", "empty assistant body stays empty");
        assert_eq!(row.sources.len(), 1);
        assert_eq!(row.sources[0].title, "B");

        inner.finalize_run(
            &session.id,
            &run.id,
            &buffer,
            Err(AdapterError::NoActiveRun),
            None,
        );

        let row = assistant_row(&inner.store);
        assert_eq!(row.content, "");
        assert_eq!(row.sources[0].title, "B");
        let persisted = inner.store.get_run(&run.id).unwrap().unwrap();
        assert_eq!(persisted.status, RunStatus::Failed);
        assert_eq!(persisted.last_seq, 4);
        assert!(
            persisted
                .error_message
                .as_deref()
                .is_some_and(|message| message.contains("模型请求失败"))
        );
        let system_notices: Vec<ChatMessage> = inner
            .store
            .list_messages(&session.id)
            .expect("list messages")
            .into_iter()
            .filter(|message| message.role == MessageRole::System)
            .collect();
        assert_eq!(system_notices.len(), 1);
        assert!(system_notices[0].content.contains("本轮失败（模型）"));
        assert!(system_notices[0].content.contains("no active run"));
        assert!(inner.store.queue_is_paused(&session.id).unwrap());
        assert!(!lock(&inner.runtime).active_runs.contains_key(&session.id));
        assert!(inner.coordinator.active_run(&session.id).unwrap().is_none());

        // Simulate a stale timer flush arriving after the terminal state was
        // persisted: it must not overwrite the failed run or the message.
        inner.flush_run_buffer(&run.id, &buffer);
        let persisted_after = inner.store.get_run(&run.id).unwrap().unwrap();
        assert_eq!(persisted_after.status, RunStatus::Failed);
        assert_eq!(persisted_after.last_seq, 4);
        assert_eq!(persisted_after.error_message, persisted.error_message);
        let row_after = assistant_row(&inner.store);
        assert_eq!(row_after.content, "");
        assert_eq!(row_after.sources, row.sources);
        assert_eq!(
            inner
                .store
                .list_messages(&session.id)
                .expect("list messages")
                .into_iter()
                .filter(|message| message.role == MessageRole::System)
                .count(),
            1
        );
    }
    fn normalize_test_image(
        id: &str,
        number: u32,
        bytes: &[u8],
        reference: Option<std::ops::Range<usize>>,
    ) -> ImageAttachment {
        ImageAttachment {
            source: None,
            id: id.to_string(),
            number,
            mime_type: "image/png".to_string(),
            width: 4,
            height: 3,
            bytes: bytes.to_vec(),
            reference: reference.map(|range| ImageReference {
                start: range.start,
                end: range.end,
            }),
        }
    }

    #[test]
    fn normalize_submission_synthesizes_only_image_references() {
        let attachments = vec![
            normalize_test_image("img-1", 1, b"one", None),
            normalize_test_image("img-3", 3, b"three", None),
        ];
        let (content, normalized) =
            normalize_submission("   ".to_string(), attachments).expect("only-image submit");
        assert_eq!(content, "#图片1 #图片3");
        assert_eq!(normalized.len(), 2);
        assert_eq!(
            normalized[0].reference,
            Some(ImageReference { start: 0, end: 8 })
        );
        assert_eq!(
            normalized[1].reference,
            Some(ImageReference { start: 9, end: 17 })
        );
        for attachment in &normalized {
            let reference = attachment.reference.unwrap();
            assert_eq!(
                content.get(reference.start..reference.end),
                Some(attachment.label().as_str())
            );
        }
    }

    #[test]
    fn normalize_submission_keeps_valid_references_and_clears_lookalikes() {
        let content = "请看 #图片1 和 #图片1".to_string();
        let start = content.find("#图片1").unwrap();
        let second = content.rfind("#图片1").unwrap();
        let attachments = vec![
            normalize_test_image("img-1", 1, b"one", Some(start..start + 8)),
            normalize_test_image("img-2", 2, b"two", Some(second..second + 8)),
            normalize_test_image("img-blank", 2, b"dup", None),
        ];
        let (content, normalized) = normalize_submission(content, attachments).expect("submit");
        assert!(normalized[0].reference.is_some());
        // A reference whose text is not the attachment's own `#图片N` label
        // is cleared so hand-typed lookalike text is never linked.
        assert_eq!(normalized[1].reference, None);
        assert_eq!(normalized[2].reference, None);
        for attachment in &normalized {
            if let Some(reference) = attachment.reference {
                assert_eq!(
                    content.get(reference.start..reference.end),
                    Some(attachment.label().as_str())
                );
            }
        }
        // Reference ending past the content is also cleared, never clamped.
        let (_, normalized) = normalize_submission(
            "短文本".to_string(),
            vec![normalize_test_image("img-1", 1, b"one", Some(10..18))],
        )
        .expect("out-of-range reference is cleared");
        assert_eq!(normalized[0].reference, None);
    }

    #[test]
    fn normalize_submission_replaces_missing_or_duplicate_ids() {
        let attachments = vec![
            normalize_test_image("", 1, b"one", None),
            normalize_test_image("dup", 2, b"two", None),
            normalize_test_image("dup", 3, b"three", None),
        ];
        let (_, normalized) =
            normalize_submission("看图".to_string(), attachments).expect("submit");
        let ids: std::collections::HashSet<&str> =
            normalized.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(ids.len(), 3);
        assert!(normalized.iter().all(|item| !item.id.trim().is_empty()));
    }

    #[test]
    fn normalize_submission_rejects_invalid_attachments() {
        let too_many: Vec<ImageAttachment> = (0..=MAX_IMAGE_ATTACHMENTS)
            .map(|index| {
                normalize_test_image(&format!("img-{index}"), index as u32 + 1, b"x", None)
            })
            .collect();
        assert!(
            normalize_submission("x".to_string(), too_many)
                .unwrap_err()
                .to_string()
                .contains("最多")
        );

        let empty = normalize_test_image("empty", 1, b"", None);
        assert!(
            normalize_submission("x".to_string(), vec![empty])
                .unwrap_err()
                .to_string()
                .contains("为空")
        );

        let oversized =
            normalize_test_image("big", 1, &vec![0u8; MAX_IMAGE_ATTACHMENT_BYTES + 1], None);
        assert!(
            normalize_submission("x".to_string(), vec![oversized])
                .unwrap_err()
                .to_string()
                .contains("MB")
        );

        let mut bad_mime = normalize_test_image("gif", 1, b"x", None);
        bad_mime.mime_type = "image/svg+xml".into();
        assert!(
            normalize_submission("x".to_string(), vec![bad_mime])
                .unwrap_err()
                .to_string()
                .contains("不支持")
        );

        let mut bad_size = normalize_test_image("zero", 1, b"x", None);
        bad_size.width = 0;
        assert!(
            normalize_submission("x".to_string(), vec![bad_size])
                .unwrap_err()
                .to_string()
                .contains("元数据")
        );

        let mut zero_number = normalize_test_image("zero-num", 0, b"x", None);
        zero_number.number = 0;
        assert!(
            normalize_submission("x".to_string(), vec![zero_number])
                .unwrap_err()
                .to_string()
                .contains("元数据")
        );
    }

    #[tokio::test]
    async fn draft_attachments_round_trip_through_snapshot_and_store() {
        let (_dir, backend, _rx) = open_test_backend();
        let session = backend.new_session().expect("create session");
        let attachment = normalize_test_image("img-1", 1, b"draft-png", Some(0..8));
        backend
            .save_draft_with_attachments(
                &session.id,
                "#图片1 待补充",
                std::slice::from_ref(&attachment),
                4,
            )
            .expect("save draft with attachment");
        let snap = backend.snapshot();
        let current = snap.current.as_ref().expect("current session");
        assert_eq!(current.draft, "#图片1 待补充");
        assert_eq!(current.draft_attachments, vec![attachment]);
        assert_eq!(current.draft_next_number, 4);
        let stored = backend
            .inner
            .store
            .get_draft(&session.id)
            .expect("read draft")
            .expect("draft exists");
        assert_eq!(stored.attachments, current.draft_attachments);
        assert_eq!(stored.next_number, 4);

        // Attachment-only draft persists even with empty content.
        let only_image = normalize_test_image("img-only", 2, b"only", None);
        backend
            .save_draft_with_attachments(&session.id, "", std::slice::from_ref(&only_image), 3)
            .expect("save only-image draft");
        let snap = backend.snapshot();
        let current = snap.current.as_ref().expect("current session");
        assert_eq!(current.draft, "");
        assert_eq!(current.draft_attachments, vec![only_image]);
        assert_eq!(current.draft_next_number, 3);

        // Clearing both text and attachments deletes the draft row.
        backend
            .save_draft_with_attachments(&session.id, "", &[], 0)
            .expect("clear draft");
        let snap = backend.snapshot();
        let current = snap.current.as_ref().expect("current session");
        assert!(current.draft.is_empty());
        assert!(current.draft_attachments.is_empty());
        assert_eq!(current.draft_next_number, 0);
    }

    #[test]
    fn explicit_vision_rejection_classifier_is_conservative() {
        for rejected in [
            "API error: HTTP 400 Bad Request: {\"error\":{\"message\":\"image input is not supported by this model\"}}",
            "HTTP 422 Unprocessable Entity: vision is not supported for this model",
            "HTTP 415 Unsupported Media Type: image_url is not supported",
            "HTTP 400 Bad Request: 当前模型不支持图片输入",
            "HTTP 400 Bad Request: 多模态输入未启用",
        ] {
            assert!(
                explicit_vision_rejection(rejected),
                "expected explicit vision rejection: {rejected}"
            );
        }
        for unrelated in [
            "HTTP 400 Bad Request: invalid request: messages are required",
            "HTTP 400 Bad Request: invalid image size",
            "HTTP 400 Bad Request: max_tokens is not supported for image models",
            "HTTP 400 Bad Request: temperature is not supported for this model",
            "HTTP 500 Internal Server Error: image input is not supported by this model",
            "HTTP 401 Unauthorized: vision is not supported",
            "image input is not supported by this model",
            "模型请求失败：连接超时",
        ] {
            assert!(
                !explicit_vision_rejection(unrelated),
                "must not treat as vision rejection: {unrelated}"
            );
        }
    }

    #[test]
    fn vision_rejection_key_changes_with_endpoint_and_model() {
        let base = ResolvedModel {
            provider_id: "local".into(),
            provider_name: "Local".into(),
            endpoint: "http://127.0.0.1:3425/v1".into(),
            model_name: "mock-model".into(),
            credential_ref: None,
            image_input: None,
        };
        let key = vision_rejection_key(&base);
        assert_eq!(key, vision_rejection_key(&base));
        let mut changed_model = base.clone();
        changed_model.model_name = "other-model".into();
        assert_ne!(key, vision_rejection_key(&changed_model));
        let mut changed_endpoint = base;
        changed_endpoint.endpoint = "http://127.0.0.1:3426/v1".into();
        assert_ne!(key, vision_rejection_key(&changed_endpoint));
    }
}
