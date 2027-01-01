//! Three-tier local directory layout and sandbox path checks.
//!
//! The layout separates user configuration, the Agent workspace, and runtime
//! data so that prompt-injected tool calls cannot rewrite configuration or
//! touch the SQLite database by default.

use std::path::{Component, Path, PathBuf};

use thiserror::Error;

use crate::contracts::AppPaths;

/// Environment variable that overrides `~/.metis` (used for isolated tests
/// and clean-environment validation).
pub const METIS_HOME_ENV: &str = "METIS_HOME";
/// Optional environment variable that overrides the runtime data directory.
pub const METIS_DATA_DIR_ENV: &str = "METIS_DATA_DIR";
/// Optional environment variable that overrides the shared agents skills
/// directory (`~/.agents/skills`). Setting it to an empty value or `none`
/// disables shared skill discovery.
pub const METIS_SHARED_SKILLS_DIR_ENV: &str = "METIS_SHARED_SKILLS_DIR";

const APP_DIR_NAME: &str = "metis";
const HOME_DIR_NAME: &str = ".metis";
const WORKSPACE_DIR_NAME: &str = "workspace";
const ISOLATED_DATA_DIR_NAME: &str = "data";
const CONFIG_FILE_NAME: &str = "config.toml";
const DATABASE_FILE_NAME: &str = "metis.db";
const SOUL_FILE_NAME: &str = "SOUL.md";
const MEMORY_INDEX_FILE_NAME: &str = "MEMORY.md";
const MEMORY_DIR_NAME: &str = "memory";
const MEMORY_JOURNAL_DIR_NAME: &str = "journal";
const SKILLS_DIR_NAME: &str = "skills";
const MEMORY_HISTORY_FILE_NAME: &str = "memory-history.json";
const SHARED_AGENTS_DIR_NAME: &str = ".agents";
const SHARED_SKILLS_DIR_NAME: &str = "skills";

/// A resolved per-session workspace root. `is_default` is true when the
/// session uses the built-in `~/.metis/workspace` directory (stored as `None`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceRoot {
    pub path: PathBuf,
    pub is_default: bool,
}

/// Availability snapshot for a session workspace root. A missing custom root
/// is reported as unavailable and never silently maps back to the default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceRootStatus {
    pub root: PathBuf,
    pub is_default: bool,
    pub available: bool,
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum WorkspaceRootError {
    #[error("工作区路径无效")]
    Invalid,
    #[error("工作区不存在：{0}")]
    NotFound(String),
    #[error("工作区不是文件夹：{0}")]
    NotDirectory(String),
    #[error("不能将受保护的目录设为工作区：{0}")]
    Protected(String),
    #[error("无法访问工作区：{0}")]
    Inaccessible(String),
}

#[derive(Debug, Error)]
pub enum PathError {
    #[error("failed to create directory {path}: {source}")]
    CreateDir {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("path {path} escapes the agent workspace {workspace}")]
    OutsideWorkspace { path: PathBuf, workspace: PathBuf },
    #[error("path {path} is protected from agent access")]
    ProtectedPath { path: PathBuf },
}

impl AppPaths {
    /// Resolve the standard three-tier directory layout from the process
    /// environment.
    pub fn resolve() -> Self {
        Self::resolve_with_env(|key| std::env::var(key).ok())
    }

    /// Resolve the layout from an injected environment lookup.
    ///
    /// This is the testable form of [`AppPaths::resolve`]. When
    /// `METIS_HOME` is set, runtime data is isolated under
    /// `<METIS_HOME>/data` unless `METIS_DATA_DIR` is also set. Without
    /// `METIS_HOME`, Windows data lives in `%LOCALAPPDATA%\metis\` and the
    /// home directory in `%USERPROFILE%\.metis\` (cross-platform fallback:
    /// `~/.metis/` and `$XDG_DATA_HOME/metis` or `~/.local/share/metis`).
    pub fn resolve_with_env<F>(env: F) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        let lookup = |key: &str| {
            env(key)
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        };

        let explicit_home = lookup(METIS_HOME_ENV);
        let home_dir = match &explicit_home {
            Some(home) => PathBuf::from(home),
            None => default_home_dir(&lookup),
        };
        let workspace_dir = home_dir.join(WORKSPACE_DIR_NAME);
        let data_dir = match lookup(METIS_DATA_DIR_ENV) {
            Some(data) => PathBuf::from(data),
            None if explicit_home.is_some() => home_dir.join(ISOLATED_DATA_DIR_NAME),
            None => default_data_dir(&lookup),
        };

        Self {
            home_dir,
            workspace_dir,
            data_dir,
        }
    }

    /// Build an isolated layout rooted at `home_dir`.
    pub fn from_home(home_dir: impl Into<PathBuf>) -> Self {
        let home_dir = home_dir.into();
        let workspace_dir = home_dir.join(WORKSPACE_DIR_NAME);
        let data_dir = home_dir.join(ISOLATED_DATA_DIR_NAME);
        Self {
            home_dir,
            workspace_dir,
            data_dir,
        }
    }

    /// Path of the TOML configuration file.
    pub fn config_path(&self) -> PathBuf {
        self.home_dir.join(CONFIG_FILE_NAME)
    }

    /// Path of the runtime SQLite database.
    pub fn database_path(&self) -> PathBuf {
        self.data_dir.join(DATABASE_FILE_NAME)
    }

    /// Path of the editable long-term persona file (`SOUL.md`).
    pub fn soul_path(&self) -> PathBuf {
        self.home_dir.join(SOUL_FILE_NAME)
    }

    /// Path of the compact one-line-per-fact memory index (`MEMORY.md`).
    pub fn memory_index_path(&self) -> PathBuf {
        self.home_dir.join(MEMORY_INDEX_FILE_NAME)
    }

    /// Directory holding longer per-topic memory notes.
    pub fn memory_dir(&self) -> PathBuf {
        self.home_dir.join(MEMORY_DIR_NAME)
    }

    /// Directory holding monthly memory journal files.
    pub fn memory_journal_dir(&self) -> PathBuf {
        self.memory_dir().join(MEMORY_JOURNAL_DIR_NAME)
    }

    /// Directory holding Metis-owned skills.
    pub fn skills_dir(&self) -> PathBuf {
        self.home_dir.join(SKILLS_DIR_NAME)
    }

    /// Path of the host-side memory audit and undo history.
    pub fn memory_history_path(&self) -> PathBuf {
        self.data_dir.join(MEMORY_HISTORY_FILE_NAME)
    }

    /// Resolve the shared agents skills directory from the process environment.
    pub fn resolve_shared_skills_dir() -> Option<PathBuf> {
        Self::resolve_shared_skills_dir_with_env(|key| std::env::var(key).ok())
    }

    /// Resolve the shared agents skills directory from an injected environment
    /// lookup.
    ///
    /// `METIS_SHARED_SKILLS_DIR` wins when present (an empty value or `none`
    /// disables shared skills). Otherwise the cross-agent convention
    /// `<home>/.agents/skills` is used, where `<home>` is `USERPROFILE` on
    /// Windows (fallback `HOME`) and `HOME` on Unix (fallback `USERPROFILE`).
    pub fn resolve_shared_skills_dir_with_env<F>(env: F) -> Option<PathBuf>
    where
        F: Fn(&str) -> Option<String>,
    {
        if let Some(configured) = env(METIS_SHARED_SKILLS_DIR_ENV) {
            let trimmed = configured.trim();
            if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
                return None;
            }
            return Some(PathBuf::from(trimmed));
        }

        let lookup = |key: &str| {
            env(key)
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        };
        #[cfg(windows)]
        let home = lookup("USERPROFILE").or_else(|| lookup("HOME"));
        #[cfg(not(windows))]
        let home = lookup("HOME").or_else(|| lookup("USERPROFILE"));
        home.map(|home| {
            PathBuf::from(home)
                .join(SHARED_AGENTS_DIR_NAME)
                .join(SHARED_SKILLS_DIR_NAME)
        })
    }

    /// Return `true` when `path` is the memory index (`MEMORY.md`) or lives
    /// inside the memory directory (`memory/`).
    pub fn is_memory_path(&self, path: &Path) -> bool {
        let normalized = normalize_under(&self.workspace_dir, path);
        if path_within_absolute(&normalized, &self.memory_dir()) {
            return true;
        }
        path_eq_absolute(&normalized, &self.memory_index_path())
    }

    /// Return `true` when `path` is the persona file (`SOUL.md`).
    pub fn is_soul_path(&self, path: &Path) -> bool {
        let normalized = normalize_under(&self.workspace_dir, path);
        path_eq_absolute(&normalized, &self.soul_path())
    }

    /// Return `true` when `path` lives inside the Metis-owned skills
    /// directory (`~/.metis/skills/`).
    pub fn is_metis_skill_path(&self, path: &Path) -> bool {
        let normalized = normalize_under(&self.workspace_dir, path);
        path_within_absolute(&normalized, &self.skills_dir())
    }

    /// Return `true` when `path` is a Metis-owned skill or lives inside the
    /// optional shared agents skills directory.
    pub fn is_skill_path(&self, path: &Path, shared_skills_dir: Option<&Path>) -> bool {
        if self.is_metis_skill_path(path) {
            return true;
        }
        let Some(shared) = shared_skills_dir else {
            return false;
        };
        let normalized = normalize_under(&self.workspace_dir, path);
        let shared = normalize_under(&self.workspace_dir, shared);
        path_within_absolute(&normalized, &shared)
    }

    /// Return `true` when `path` lies inside the runtime data directory
    /// (`%LOCALAPPDATA%\metis\` or isolated `<METIS_HOME>/data`), which stores
    /// `metis.db`, `memory-history.json`, and logs and is hard-denied for both
    /// reads and writes.
    pub fn is_hard_protected_data_path(&self, path: &Path) -> bool {
        let normalized = normalize_under(&self.workspace_dir, path);
        path_within_absolute(&normalized, &self.data_dir)
    }

    /// Return `true` when `path` is a hard-protected location that the Agent
    /// must never modify: anything in the runtime data directory, the
    /// configuration file, or anything under the Metis home directory except
    /// the workspace, `MEMORY.md`, `memory/**`, `SOUL.md`, and `skills/**`.
    pub fn is_hard_protected_path(&self, path: &Path) -> bool {
        if self.is_hard_protected_data_path(path) {
            return true;
        }
        let normalized = normalize_under(&self.workspace_dir, path);
        if path_eq_absolute(&normalized, &self.config_path()) {
            return true;
        }
        if path_within_absolute(&normalized, &self.home_dir) {
            if path_within_absolute(&normalized, &self.workspace_dir) {
                return false;
            }
            return !(self.is_memory_path(path)
                || self.is_soul_path(path)
                || self.is_metis_skill_path(path));
        }
        false
    }

    /// Built-in default workspace root (`<home>/workspace`), independent of any
    /// per-session override applied with [`AppPaths::with_workspace_root`].
    pub fn default_workspace_root(&self) -> PathBuf {
        self.home_dir.join(WORKSPACE_DIR_NAME)
    }

    /// Effective root for a session whose persisted `workspace_root` is
    /// `stored` (`None` means the built-in default). Pure and lexical; use
    /// [`AppPaths::workspace_status`] when filesystem availability is needed.
    pub fn workspace_root(&self, stored: Option<&Path>) -> WorkspaceRoot {
        let default = self.default_workspace_root();
        match stored {
            None => WorkspaceRoot {
                path: normalize_path(&default),
                is_default: true,
            },
            Some(path) if path_eq_absolute(&normalize_path(path), &normalize_path(&default)) => {
                WorkspaceRoot {
                    path: normalize_path(&default),
                    is_default: true,
                }
            }
            Some(path) => WorkspaceRoot {
                path: normalize_path(path),
                is_default: false,
            },
        }
    }

    /// Describe whether the effective root currently exists as a directory.
    /// Checks the filesystem, so callers must stay off the GPUI main thread.
    pub fn workspace_status(&self, stored: Option<&Path>) -> WorkspaceRootStatus {
        let root = self.workspace_root(stored);
        let available = root.path.is_dir();
        WorkspaceRootStatus {
            root: root.path,
            is_default: root.is_default,
            available,
        }
    }

    /// Clone these paths with `workspace_dir` replaced by the effective root
    /// for `stored` (`None` keeps the default workspace).
    pub fn with_workspace_root(&self, stored: Option<&Path>) -> AppPaths {
        let mut paths = self.clone();
        paths.workspace_dir = self.workspace_root(stored).path;
        paths
    }

    /// Validate a user-selected folder as a session workspace root.
    ///
    /// The folder must already exist and be a directory. Canonical paths are
    /// compared so symlinks cannot smuggle protected locations in:
    /// - the built-in `~/.metis/workspace` (and subdirectories) resolves as the
    ///   default root;
    /// - anything else under `~/.metis`, the runtime data directory, the
    ///   Metis skills/memory directories, or an optional shared skills root is
    ///   rejected;
    /// - filesystem roots and ancestors of any protected directory are
    ///   rejected so workspace privileges are never widened over config, data
    ///   or existing workspace files.
    pub fn validate_workspace_root(
        &self,
        requested: &Path,
        shared_skills_dir: Option<&Path>,
    ) -> Result<WorkspaceRoot, WorkspaceRootError> {
        if requested.as_os_str().is_empty() || !requested.is_absolute() {
            return Err(WorkspaceRootError::Invalid);
        }
        let display_request = normalize_path(requested);
        let candidate = canonicalize_existing_dir(requested).map_err(|kind| match kind {
            CandidateError::NotFound => {
                WorkspaceRootError::NotFound(display_request.display().to_string())
            }
            CandidateError::NotDirectory => {
                WorkspaceRootError::NotDirectory(display_request.display().to_string())
            }
            CandidateError::Inaccessible => {
                WorkspaceRootError::Inaccessible(display_request.display().to_string())
            }
        })?;
        let protected = |path: &Path| WorkspaceRootError::Protected(path.display().to_string());
        if candidate
            .components()
            .all(|component| !matches!(component, Component::Normal(_)))
        {
            return Err(protected(&candidate));
        }

        let home = canonicalize_best_effort(&self.home_dir);
        let data = canonicalize_best_effort(&self.data_dir);
        let skills = canonicalize_best_effort(&self.skills_dir());
        let memory = canonicalize_best_effort(&self.memory_dir());
        let shared = shared_skills_dir.map(canonicalize_best_effort);
        let default_lexical = normalize_path(&self.default_workspace_root());
        let default_root = canonicalize_best_effort(&default_lexical);
        let protected_roots = [&home, &data, &skills, &memory];
        // The default workspace is only trusted when it is the real
        // `<home>/workspace` directory or an external directory that is not a
        // protected location (or an ancestor of one). A symlink that redirects
        // `~/.metis/workspace` into config/data/skills must not grant workspace
        // privileges over protected paths.
        let default_points_into_protected = protected_roots
            .iter()
            .any(|root| path_within_absolute(&default_root, root))
            || shared
                .as_ref()
                .is_some_and(|root| path_within_absolute(&default_root, root))
            || protected_roots
                .iter()
                .any(|root| path_within_absolute(root, &default_root))
            || shared
                .as_ref()
                .is_some_and(|root| path_within_absolute(root, &default_root));
        let default_is_canonical = path_eq_absolute(&default_root, &home.join(WORKSPACE_DIR_NAME));
        let default_safe = default_is_canonical || !default_points_into_protected;
        if default_safe && path_within_absolute(&candidate, &default_root) {
            if path_eq_absolute(&candidate, &default_root) {
                return Ok(WorkspaceRoot {
                    path: default_lexical,
                    is_default: true,
                });
            }
            return Ok(WorkspaceRoot {
                path: candidate,
                is_default: false,
            });
        }

        if path_within_absolute(&candidate, &home)
            || path_within_absolute(&candidate, &data)
            || path_within_absolute(&candidate, &skills)
            || path_within_absolute(&candidate, &memory)
            || shared
                .as_ref()
                .is_some_and(|root| path_within_absolute(&candidate, root))
        {
            return Err(protected(&candidate));
        }
        let ancestors = [
            Some(home),
            Some(data),
            Some(default_root),
            Some(skills),
            Some(memory),
            shared,
        ];
        if ancestors
            .iter()
            .flatten()
            .any(|root| path_within_absolute(root, &candidate))
        {
            return Err(protected(&candidate));
        }
        Ok(WorkspaceRoot {
            path: candidate,
            is_default: false,
        })
    }

    /// Create the home, workspace, and data directories when missing.
    pub fn ensure_directories(&self) -> Result<(), PathError> {
        for dir in [&self.home_dir, &self.workspace_dir, &self.data_dir] {
            std::fs::create_dir_all(dir).map_err(|source| PathError::CreateDir {
                path: dir.clone(),
                source,
            })?;
        }
        Ok(())
    }

    /// Resolve a user-selected file before classification. Refuse links escaping
    /// the workspace and direct or indirect access to runtime state.
    pub fn checked_input_file(&self, path: &Path) -> Result<PathBuf, String> {
        let real = std::fs::canonicalize(path)
            .map(strip_verbatim_prefix)
            .map_err(|_| "文件不存在或无法访问".to_owned())?;
        let data = canonicalize_best_effort(&self.data_dir);
        if self.is_hard_protected_data_path(path)
            || path_within_absolute(&real, &data)
            || (self.is_within_workspace(path) && !self.is_within_workspace(&real))
        {
            return Err("受保护的路径或越界链接".into());
        }
        if !real.is_file() {
            return Err("请选择普通文件".into());
        }
        Ok(real)
    }

    /// Return `true` when `path` normalizes to the workspace or a descendant
    /// of it. Relative paths are interpreted relative to the workspace (the
    /// Agent default `cwd`). `..` escapes are resolved lexically before the
    /// check.
    pub fn is_within_workspace(&self, path: &Path) -> bool {
        let normalized = normalize_under(&self.workspace_dir, path);
        path_within_absolute(&normalized, &self.workspace_dir)
    }

    /// Return `true` when `path` belongs to protected configuration or runtime
    /// data: anything under the home directory outside the workspace, or
    /// anything under the runtime data directory.
    pub fn is_protected_config_or_data(&self, path: &Path) -> bool {
        let normalized = normalize_under(&self.workspace_dir, path);
        if path_within_absolute(&normalized, &self.data_dir) {
            return true;
        }
        path_within_absolute(&normalized, &self.home_dir)
            && !path_within_absolute(&normalized, &self.workspace_dir)
    }

    /// Resolve `path` against the workspace and reject escapes or protected
    /// locations. Returns the normalized absolute path on success.
    pub fn ensure_agent_writable(&self, path: &Path) -> Result<PathBuf, PathError> {
        let normalized = normalize_under(&self.workspace_dir, path);
        if !path_within_absolute(&normalized, &self.workspace_dir) {
            return Err(PathError::OutsideWorkspace {
                path: normalized,
                workspace: normalize_path(&self.workspace_dir),
            });
        }
        if self.is_protected_config_or_data(&normalized) {
            return Err(PathError::ProtectedPath { path: normalized });
        }
        Ok(normalized)
    }
}

/// Lexically normalize a path to an absolute path without touching the
/// filesystem. Relative paths are resolved against the current directory.
pub fn normalize_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        normalize_absolute(path)
    } else {
        match std::env::current_dir() {
            Ok(cwd) => normalize_absolute(&cwd.join(path)),
            Err(_) => normalize_absolute(path),
        }
    }
}

fn normalize_under(base: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        normalize_absolute(path)
    } else if base.is_absolute() {
        normalize_absolute(&base.join(path))
    } else {
        normalize_absolute(&normalize_path(base).join(path))
    }
}

enum CandidateError {
    NotFound,
    NotDirectory,
    Inaccessible,
}

fn canonicalize_existing_dir(path: &Path) -> Result<PathBuf, CandidateError> {
    match std::fs::canonicalize(path) {
        Ok(real) => match std::fs::metadata(&real) {
            Ok(metadata) if metadata.is_dir() => Ok(strip_verbatim_prefix(real)),
            Ok(_) => Err(CandidateError::NotDirectory),
            Err(_) => Err(CandidateError::Inaccessible),
        },
        Err(_) => match std::fs::metadata(path) {
            Ok(metadata) if metadata.is_dir() => Err(CandidateError::Inaccessible),
            Ok(_) => Err(CandidateError::NotDirectory),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Err(CandidateError::NotFound)
            }
            Err(_) => Err(CandidateError::Inaccessible),
        },
    }
}

fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let text = path.to_string_lossy();
        if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = text.strip_prefix(r"\\?\")
            && rest.len() >= 2
            && rest.as_bytes()[..1].iter().all(u8::is_ascii_alphabetic)
            && rest.as_bytes()[1] == b':'
        {
            return PathBuf::from(rest);
        }
    }
    path
}

fn canonicalize_best_effort(path: &Path) -> PathBuf {
    if let Ok(real) = std::fs::canonicalize(path) {
        return strip_verbatim_prefix(real);
    }
    let mut suffix = Vec::new();
    let mut current = normalize_path(path);
    loop {
        match (current.parent(), current.file_name()) {
            (Some(parent), Some(name)) if parent != current => {
                suffix.push(name.to_os_string());
                current = parent.to_path_buf();
            }
            _ => return normalize_path(path),
        }
        if let Ok(real) = std::fs::canonicalize(&current) {
            let mut resolved = strip_verbatim_prefix(real);
            for part in suffix.iter().rev() {
                resolved.push(part);
            }
            return resolved;
        }
    }
}

fn normalize_absolute(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(Path::new(std::path::MAIN_SEPARATOR_STR)),
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(
                    normalized.components().next_back(),
                    Some(Component::Normal(_))
                ) {
                    normalized.pop();
                }
            }
            Component::Normal(segment) => normalized.push(segment),
        }
    }
    normalized
}

fn path_within_absolute(path: &Path, base: &Path) -> bool {
    let path_key = comparison_key(path);
    let base_key = comparison_key(base);
    let base_key = base_key.trim_end_matches('/');
    if base_key.is_empty() {
        return path_key.starts_with('/');
    }
    path_key == base_key
        || path_key
            .strip_prefix(base_key)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn path_eq_absolute(path: &Path, other: &Path) -> bool {
    comparison_key(path) == comparison_key(other)
}

fn comparison_key(path: &Path) -> String {
    let normalized = normalize_path(path);
    let key = normalized.to_string_lossy().replace('\\', "/");
    #[cfg(windows)]
    {
        key.to_lowercase()
    }
    #[cfg(not(windows))]
    {
        key
    }
}

#[cfg(windows)]
fn default_home_dir<F>(env: &F) -> PathBuf
where
    F: Fn(&str) -> Option<String>,
{
    env("USERPROFILE")
        .or_else(|| env("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join(HOME_DIR_NAME)
}

#[cfg(not(windows))]
fn default_home_dir<F>(env: &F) -> PathBuf
where
    F: Fn(&str) -> Option<String>,
{
    env("HOME")
        .or_else(|| env("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join(HOME_DIR_NAME)
}

#[cfg(windows)]
fn default_data_dir<F>(env: &F) -> PathBuf
where
    F: Fn(&str) -> Option<String>,
{
    if let Some(local_app_data) = env("LOCALAPPDATA") {
        return PathBuf::from(local_app_data).join(APP_DIR_NAME);
    }
    if let Some(user_profile) = env("USERPROFILE") {
        return PathBuf::from(user_profile)
            .join("AppData")
            .join("Local")
            .join(APP_DIR_NAME);
    }
    default_home_dir(env).join("data")
}

#[cfg(not(windows))]
fn default_data_dir<F>(env: &F) -> PathBuf
where
    F: Fn(&str) -> Option<String>,
{
    if let Some(xdg_data_home) = env("XDG_DATA_HOME") {
        return PathBuf::from(xdg_data_home).join(APP_DIR_NAME);
    }
    if let Some(home) = env("HOME") {
        return PathBuf::from(home)
            .join(".local")
            .join("share")
            .join(APP_DIR_NAME);
    }
    default_home_dir(env).join("data")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env_map(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        move |key| map.get(key).cloned()
    }

    #[test]
    fn metis_home_overrides_home_and_isolates_data() {
        let env = env_map(&[
            ("METIS_HOME", "/tmp/metis-isolated"),
            ("USERPROFILE", "/tmp/profile"),
            ("LOCALAPPDATA", "/tmp/localappdata"),
        ]);
        let paths = AppPaths::resolve_with_env(env);
        assert_eq!(paths.home_dir, PathBuf::from("/tmp/metis-isolated"));
        assert_eq!(
            paths.workspace_dir,
            PathBuf::from("/tmp/metis-isolated/workspace")
        );
        assert_eq!(paths.data_dir, PathBuf::from("/tmp/metis-isolated/data"));
        assert_eq!(
            paths.config_path(),
            PathBuf::from("/tmp/metis-isolated/config.toml")
        );
        assert_eq!(
            paths.database_path(),
            PathBuf::from("/tmp/metis-isolated/data/metis.db")
        );
    }

    #[test]
    fn explicit_data_dir_wins_over_isolated_default() {
        let env = env_map(&[
            ("METIS_HOME", "/tmp/metis-home"),
            ("METIS_DATA_DIR", "/tmp/metis-runtime"),
        ]);
        let paths = AppPaths::resolve_with_env(env);
        assert_eq!(paths.data_dir, PathBuf::from("/tmp/metis-runtime"));
        assert_eq!(
            paths.workspace_dir,
            PathBuf::from("/tmp/metis-home/workspace")
        );
    }

    #[test]
    fn empty_env_values_are_ignored() {
        let env = env_map(&[
            ("METIS_HOME", "   "),
            ("METIS_DATA_DIR", ""),
            ("USERPROFILE", "/tmp/profile"),
            ("LOCALAPPDATA", "/tmp/localappdata"),
        ]);
        let paths = AppPaths::resolve_with_env(env);
        assert_eq!(paths.home_dir, PathBuf::from("/tmp/profile/.metis"));
        assert_eq!(
            paths.workspace_dir,
            PathBuf::from("/tmp/profile/.metis/workspace")
        );
        #[cfg(windows)]
        assert_eq!(paths.data_dir, PathBuf::from("/tmp/localappdata/metis"));
        #[cfg(not(windows))]
        assert_eq!(paths.data_dir, PathBuf::from("/tmp/profile/.metis/data"));
    }

    #[test]
    fn default_windows_layout_uses_profile_and_localappdata() {
        let env = env_map(&[
            ("USERPROFILE", "/tmp/profile"),
            ("LOCALAPPDATA", "/tmp/localappdata"),
        ]);
        let paths = AppPaths::resolve_with_env(env);
        assert_eq!(paths.home_dir, PathBuf::from("/tmp/profile/.metis"));
        assert_eq!(
            paths.workspace_dir,
            PathBuf::from("/tmp/profile/.metis/workspace")
        );
        #[cfg(windows)]
        assert_eq!(paths.data_dir, PathBuf::from("/tmp/localappdata/metis"));
    }

    #[test]
    fn workspace_sandbox_blocks_escape_and_protected_paths() {
        let root = std::env::temp_dir().join(format!("metis-paths-{}", uuid::Uuid::new_v4()));
        let paths = AppPaths::from_home(&root);

        assert!(paths.is_within_workspace(Path::new("notes.txt")));
        assert!(paths.is_within_workspace(Path::new("sub/dir/notes.txt")));
        assert!(paths.is_within_workspace(&paths.workspace_dir));
        assert!(paths.is_within_workspace(&paths.workspace_dir.join("sub/../a.txt")));

        // Escapes via `..` are rejected even when they start inside the workspace.
        assert!(!paths.is_within_workspace(Path::new("../config.toml")));
        assert!(!paths.is_within_workspace(&paths.workspace_dir.join("../config.toml")));
        assert!(!paths.is_within_workspace(&paths.workspace_dir.join("sub/../../config.toml")));
        assert!(!paths.is_within_workspace(Path::new("..")));
        assert!(!paths.is_within_workspace(&paths.home_dir.join("config.toml")));
        assert!(!paths.is_within_workspace(&paths.data_dir.join("metis.db")));

        // Paths sharing a prefix with the workspace are not inside it.
        let sibling = root.join("workspace2").join("notes.txt");
        assert!(!paths.is_within_workspace(&sibling));

        // Config, assets, and runtime data are protected; workspace files are not.
        assert!(paths.is_protected_config_or_data(Path::new("../config.toml")));
        assert!(paths.is_protected_config_or_data(&paths.config_path()));
        assert!(paths.is_protected_config_or_data(&paths.home_dir.join("mcp.json")));
        assert!(paths.is_protected_config_or_data(&paths.home_dir));
        assert!(paths.is_protected_config_or_data(&paths.data_dir.join("metis.db")));
        assert!(paths.is_protected_config_or_data(Path::new("../data/metis.db")));
        assert!(!paths.is_protected_config_or_data(Path::new("notes.txt")));
        assert!(!paths.is_protected_config_or_data(&paths.workspace_dir.join("notes.txt")));
    }

    #[test]
    fn ensure_agent_writable_returns_normalized_path_or_error() {
        let root = std::env::temp_dir().join(format!("metis-paths-{}", uuid::Uuid::new_v4()));
        let paths = AppPaths::from_home(&root);

        let normalized = paths
            .ensure_agent_writable(Path::new("sub/../notes.txt"))
            .expect("workspace path should be allowed");
        assert_eq!(
            normalized,
            normalize_path(&paths.workspace_dir.join("notes.txt"))
        );

        let escape = paths.ensure_agent_writable(Path::new("../config.toml"));
        assert!(matches!(escape, Err(PathError::OutsideWorkspace { .. })));

        let absolute_protected = paths.ensure_agent_writable(&paths.data_dir.join("metis.db"));
        assert!(matches!(
            absolute_protected,
            Err(PathError::OutsideWorkspace { .. })
        ));
    }

    #[test]
    fn ensure_directories_creates_all_three_tiers() {
        let root = std::env::temp_dir().join(format!("metis-paths-{}", uuid::Uuid::new_v4()));
        let paths = AppPaths::from_home(&root);
        paths
            .ensure_directories()
            .expect("directories should be created");
        assert!(paths.home_dir.is_dir());
        assert!(paths.workspace_dir.is_dir());
        assert!(paths.data_dir.is_dir());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn windows_comparison_is_case_insensitive() {
        let paths = AppPaths::from_home(r"C:\Users\Example\.metis");
        assert!(paths.is_within_workspace(Path::new(r"C:\USERS\EXAMPLE\.METIS\WORKSPACE\a.txt")));
        assert!(!paths.is_within_workspace(Path::new(r"C:\Users\Example\.metis\config.toml")));
        assert!(
            paths.is_protected_config_or_data(Path::new(r"C:\Users\Example\.metis\config.toml"))
        );
    }

    #[test]
    fn asset_paths_and_shared_skills_resolution() {
        let paths = AppPaths::from_home("/tmp/metis-root");
        assert_eq!(paths.soul_path(), PathBuf::from("/tmp/metis-root/SOUL.md"));
        assert_eq!(
            paths.memory_index_path(),
            PathBuf::from("/tmp/metis-root/MEMORY.md")
        );
        assert_eq!(paths.memory_dir(), PathBuf::from("/tmp/metis-root/memory"));
        assert_eq!(
            paths.memory_journal_dir(),
            PathBuf::from("/tmp/metis-root/memory/journal")
        );
        assert_eq!(paths.skills_dir(), PathBuf::from("/tmp/metis-root/skills"));
        assert_eq!(
            paths.memory_history_path(),
            PathBuf::from("/tmp/metis-root/data/memory-history.json")
        );

        let custom_env = env_map(&[("METIS_SHARED_SKILLS_DIR", "  /opt/shared/skills  ")]);
        assert_eq!(
            AppPaths::resolve_shared_skills_dir_with_env(custom_env),
            Some(PathBuf::from("/opt/shared/skills"))
        );

        for disable in ["", "   ", "none", "NONE", " None "] {
            let env = env_map(&[
                ("METIS_SHARED_SKILLS_DIR", disable),
                ("USERPROFILE", "/tmp/profile"),
                ("HOME", "/tmp/home"),
            ]);
            assert_eq!(AppPaths::resolve_shared_skills_dir_with_env(env), None);
        }

        let fallback_env = env_map(&[("USERPROFILE", "/tmp/profile"), ("HOME", "/tmp/home")]);
        let fallback = AppPaths::resolve_shared_skills_dir_with_env(fallback_env);
        #[cfg(windows)]
        assert_eq!(fallback, Some(PathBuf::from("/tmp/profile/.agents/skills")));
        #[cfg(not(windows))]
        assert_eq!(fallback, Some(PathBuf::from("/tmp/home/.agents/skills")));

        let empty_env = env_map(&[]);
        assert_eq!(
            AppPaths::resolve_shared_skills_dir_with_env(empty_env),
            None
        );
    }

    #[cfg(windows)]
    fn link_dir(source: &Path, link: &Path) -> bool {
        std::os::windows::fs::symlink_dir(source, link).is_ok()
    }

    #[cfg(unix)]
    fn link_dir(source: &Path, link: &Path) -> bool {
        std::os::unix::fs::symlink(source, link).is_ok()
    }

    #[test]
    fn workspace_status_reports_missing_custom_root_without_falling_back() {
        let root = std::env::temp_dir().join(format!("metis-ws-{}", uuid::Uuid::new_v4()));
        let outer = std::env::temp_dir().join(format!("metis-ws-ext-{}", uuid::Uuid::new_v4()));
        let paths = AppPaths::from_home(&root);
        let custom = outer.join("project");
        std::fs::create_dir_all(&custom).unwrap();

        let default_root = normalize_path(&paths.default_workspace_root());
        assert_eq!(paths.workspace_root(None).path, default_root);
        assert!(paths.workspace_root(None).is_default);
        let status = paths.workspace_status(None);
        assert_eq!(status.root, default_root);
        assert!(
            !status.available,
            "missing default workspace is unavailable"
        );
        std::fs::create_dir_all(&default_root).unwrap();
        assert!(paths.workspace_status(None).available);

        let custom_status = paths.workspace_status(Some(&custom));
        assert_eq!(custom_status.root, normalize_path(&custom));
        assert!(!custom_status.is_default);
        assert!(custom_status.available);

        std::fs::remove_dir_all(&custom).unwrap();
        let missing = paths.workspace_status(Some(&custom));
        assert_eq!(missing.root, normalize_path(&custom));
        assert!(!missing.is_default);
        assert!(!missing.available);
        assert_eq!(
            paths.with_workspace_root(Some(&custom)).workspace_dir,
            normalize_path(&custom),
            "missing custom roots must not silently fall back to the default"
        );

        let scoped = paths.with_workspace_root(Some(&custom));
        assert_eq!(scoped.home_dir, paths.home_dir);
        assert_eq!(scoped.data_dir, paths.data_dir);
        assert_eq!(
            paths
                .with_workspace_root(Some(&paths.default_workspace_root()))
                .workspace_dir,
            default_root
        );

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&outer);
    }

    #[test]
    fn validate_workspace_root_accepts_safe_folders_and_rejects_protected_paths() {
        let root = std::env::temp_dir().join(format!("metis-ws-val-{}", uuid::Uuid::new_v4()));
        let outer = std::env::temp_dir().join(format!("metis-ws-val-ext-{}", uuid::Uuid::new_v4()));
        let shared = outer.join("shared-skills");
        let custom = outer.join("project");
        let default_subdir = root.join("workspace").join("nested");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::create_dir_all(&custom).unwrap();
        std::fs::create_dir_all(&default_subdir).unwrap();
        std::fs::create_dir_all(root.join("skills")).unwrap();
        std::fs::create_dir_all(root.join("memory")).unwrap();
        std::fs::create_dir_all(root.join("data")).unwrap();
        std::fs::create_dir_all(root.join("other")).unwrap();
        std::fs::write(outer.join("not-a-dir.txt"), "file").unwrap();
        let paths = AppPaths::from_home(&root);

        let safe = paths
            .validate_workspace_root(&custom, Some(&shared))
            .expect("external folder is allowed");
        assert!(!safe.is_default);
        assert_eq!(safe.path, normalize_path(&custom));

        let default = paths
            .validate_workspace_root(&paths.default_workspace_root(), Some(&shared))
            .expect("default workspace is allowed");
        assert!(default.is_default);
        assert_eq!(
            default.path,
            normalize_path(&paths.default_workspace_root())
        );
        assert_eq!(
            paths
                .validate_workspace_root(&default_subdir, Some(&shared))
                .unwrap()
                .path,
            normalize_path(&default_subdir)
        );

        assert!(matches!(
            paths.validate_workspace_root(Path::new("relative/folder"), None),
            Err(WorkspaceRootError::Invalid)
        ));
        assert!(matches!(
            paths.validate_workspace_root(&outer.join("missing"), None),
            Err(WorkspaceRootError::NotFound(_))
        ));
        assert!(matches!(
            paths.validate_workspace_root(&outer.join("not-a-dir.txt"), None),
            Err(WorkspaceRootError::NotDirectory(_))
        ));
        for protected in [
            root.clone(),
            root.join("config.toml").parent().unwrap().to_path_buf(),
            paths.data_dir.clone(),
            paths.skills_dir(),
            paths.memory_dir(),
            shared.clone(),
            root.join("other"),
            outer.clone(), // ancestor of the Metis home directory
        ] {
            assert!(
                matches!(
                    paths.validate_workspace_root(&protected, Some(&shared)),
                    Err(WorkspaceRootError::Protected(_))
                ),
                "expected protected rejection for {}",
                protected.display()
            );
        }

        // Symlinks pointing into protected locations must be rejected.
        let link = outer.join("sneaky-link");
        if link_dir(&root, &link) {
            assert!(matches!(
                paths.validate_workspace_root(&link, Some(&shared)),
                Err(WorkspaceRootError::Protected(_))
            ));
            let _ = std::fs::remove_dir(&link);
        }
        let data_link = outer.join("data-link");
        if link_dir(&paths.data_dir, &data_link) {
            assert!(matches!(
                paths.validate_workspace_root(&data_link, Some(&shared)),
                Err(WorkspaceRootError::Protected(_))
            ));
            let _ = std::fs::remove_dir(&data_link);
        }

        // A default-workspace symlink redirecting into Metis home must not be
        // trusted as a safe workspace root.
        let default_link = root.join("workspace");
        let _ = std::fs::remove_dir_all(&default_link);
        if link_dir(&root, &default_link) {
            assert!(matches!(
                paths.validate_workspace_root(&default_link, Some(&shared)),
                Err(WorkspaceRootError::Protected(_))
            ));
        }

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&outer);
    }

    #[test]
    fn asset_and_hard_protection_classifiers() {
        let root = std::env::temp_dir().join(format!("metis-paths-{}", uuid::Uuid::new_v4()));
        let paths = AppPaths::from_home(&root);
        let shared = root.join("shared-skills");

        assert!(paths.is_memory_path(&paths.memory_index_path()));
        assert!(paths.is_memory_path(&paths.memory_dir().join("topics/rust.md")));
        assert!(paths.is_memory_path(Path::new("../MEMORY.md")));
        assert!(!paths.is_memory_path(&paths.soul_path()));
        assert!(!paths.is_memory_path(&paths.workspace_dir.join("MEMORY.md")));

        assert!(paths.is_soul_path(&paths.soul_path()));
        assert!(paths.is_soul_path(Path::new("../SOUL.md")));
        assert!(!paths.is_soul_path(&paths.memory_dir().join("SOUL.md")));

        assert!(paths.is_metis_skill_path(&paths.skills_dir()));
        assert!(paths.is_metis_skill_path(&paths.skills_dir().join("demo/SKILL.md")));
        assert!(!paths.is_metis_skill_path(&shared.join("demo/SKILL.md")));

        assert!(paths.is_skill_path(&paths.skills_dir().join("demo/SKILL.md"), None));
        assert!(!paths.is_skill_path(&shared.join("demo/SKILL.md"), None));
        assert!(paths.is_skill_path(&shared.join("demo/SKILL.md"), Some(&shared)));
        assert!(!paths.is_skill_path(&paths.workspace_dir.join("SKILL.md"), Some(&shared)));

        // Data, config, and unknown home files are hard protected.
        assert!(paths.is_hard_protected_path(&paths.config_path()));
        assert!(paths.is_hard_protected_path(&paths.data_dir.join("metis.db")));
        assert!(paths.is_hard_protected_path(&paths.memory_history_path()));
        assert!(paths.is_hard_protected_path(&paths.data_dir.join("logs/run.log")));
        assert!(paths.is_hard_protected_path(&paths.home_dir.join("mcp.json")));
        assert!(paths.is_hard_protected_path(&paths.home_dir));
        // Memory, soul, skills, and workspace files are editable.
        assert!(!paths.is_hard_protected_path(&paths.memory_index_path()));
        assert!(!paths.is_hard_protected_path(&paths.memory_dir().join("rust.md")));
        assert!(!paths.is_hard_protected_path(&paths.soul_path()));
        assert!(!paths.is_hard_protected_path(&paths.skills_dir().join("demo/SKILL.md")));
        assert!(!paths.is_hard_protected_path(&paths.workspace_dir.join("notes.txt")));
        assert!(!paths.is_hard_protected_path(Path::new("notes.txt")));
        // Existing behavior of is_protected_config_or_data is unchanged.
        assert!(paths.is_protected_config_or_data(&paths.memory_index_path()));
        assert!(!paths.is_protected_config_or_data(&paths.workspace_dir.join("notes.txt")));
    }
}
