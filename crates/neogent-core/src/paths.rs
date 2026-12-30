//! Three-tier local directory layout and sandbox path checks.
//!
//! The layout separates user configuration, the Agent workspace, and runtime
//! data so that prompt-injected tool calls cannot rewrite configuration or
//! touch the SQLite database by default.

use std::path::{Component, Path, PathBuf};

use thiserror::Error;

use crate::contracts::AppPaths;

/// Environment variable that overrides `~/.neogent` (used for isolated tests
/// and clean-environment validation).
pub const NEOGENT_HOME_ENV: &str = "NEOGENT_HOME";
/// Optional environment variable that overrides the runtime data directory.
pub const NEOGENT_DATA_DIR_ENV: &str = "NEOGENT_DATA_DIR";

const APP_DIR_NAME: &str = "neogent";
const HOME_DIR_NAME: &str = ".neogent";
const WORKSPACE_DIR_NAME: &str = "workspace";
const ISOLATED_DATA_DIR_NAME: &str = "data";
const CONFIG_FILE_NAME: &str = "config.toml";
const DATABASE_FILE_NAME: &str = "neogent.db";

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
    /// `NEOGENT_HOME` is set, runtime data is isolated under
    /// `<NEOGENT_HOME>/data` unless `NEOGENT_DATA_DIR` is also set. Without
    /// `NEOGENT_HOME`, Windows data lives in `%LOCALAPPDATA%\neogent\` and the
    /// home directory in `%USERPROFILE%\.neogent\` (cross-platform fallback:
    /// `~/.neogent/` and `$XDG_DATA_HOME/neogent` or `~/.local/share/neogent`).
    pub fn resolve_with_env<F>(env: F) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        let lookup = |key: &str| {
            env(key)
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        };

        let explicit_home = lookup(NEOGENT_HOME_ENV);
        let home_dir = match &explicit_home {
            Some(home) => PathBuf::from(home),
            None => default_home_dir(&lookup),
        };
        let workspace_dir = home_dir.join(WORKSPACE_DIR_NAME);
        let data_dir = match lookup(NEOGENT_DATA_DIR_ENV) {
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

    fn env_map(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        move |key| map.get(key).cloned()
    }

    #[test]
    fn neogent_home_overrides_home_and_isolates_data() {
        let env = env_map(&[
            ("NEOGENT_HOME", "/tmp/neogent-isolated"),
            ("USERPROFILE", "/tmp/profile"),
            ("LOCALAPPDATA", "/tmp/localappdata"),
        ]);
        let paths = AppPaths::resolve_with_env(env);
        assert_eq!(paths.home_dir, PathBuf::from("/tmp/neogent-isolated"));
        assert_eq!(
            paths.workspace_dir,
            PathBuf::from("/tmp/neogent-isolated/workspace")
        );
        assert_eq!(paths.data_dir, PathBuf::from("/tmp/neogent-isolated/data"));
        assert_eq!(
            paths.config_path(),
            PathBuf::from("/tmp/neogent-isolated/config.toml")
        );
        assert_eq!(
            paths.database_path(),
            PathBuf::from("/tmp/neogent-isolated/data/neogent.db")
        );
    }

    #[test]
    fn explicit_data_dir_wins_over_isolated_default() {
        let env = env_map(&[
            ("NEOGENT_HOME", "/tmp/neogent-home"),
            ("NEOGENT_DATA_DIR", "/tmp/neogent-runtime"),
        ]);
        let paths = AppPaths::resolve_with_env(env);
        assert_eq!(paths.data_dir, PathBuf::from("/tmp/neogent-runtime"));
        assert_eq!(
            paths.workspace_dir,
            PathBuf::from("/tmp/neogent-home/workspace")
        );
    }

    #[test]
    fn empty_env_values_are_ignored() {
        let env = env_map(&[
            ("NEOGENT_HOME", "   "),
            ("NEOGENT_DATA_DIR", ""),
            ("USERPROFILE", "/tmp/profile"),
            ("LOCALAPPDATA", "/tmp/localappdata"),
        ]);
        let paths = AppPaths::resolve_with_env(env);
        assert_eq!(paths.home_dir, PathBuf::from("/tmp/profile/.neogent"));
        assert_eq!(
            paths.workspace_dir,
            PathBuf::from("/tmp/profile/.neogent/workspace")
        );
        #[cfg(windows)]
        assert_eq!(paths.data_dir, PathBuf::from("/tmp/localappdata/neogent"));
        #[cfg(not(windows))]
        assert_eq!(paths.data_dir, PathBuf::from("/tmp/profile/.neogent/data"));
    }

    #[test]
    fn default_windows_layout_uses_profile_and_localappdata() {
        let env = env_map(&[
            ("USERPROFILE", "/tmp/profile"),
            ("LOCALAPPDATA", "/tmp/localappdata"),
        ]);
        let paths = AppPaths::resolve_with_env(env);
        assert_eq!(paths.home_dir, PathBuf::from("/tmp/profile/.neogent"));
        assert_eq!(
            paths.workspace_dir,
            PathBuf::from("/tmp/profile/.neogent/workspace")
        );
        #[cfg(windows)]
        assert_eq!(paths.data_dir, PathBuf::from("/tmp/localappdata/neogent"));
    }

    #[test]
    fn workspace_sandbox_blocks_escape_and_protected_paths() {
        let root = std::env::temp_dir().join(format!("neogent-paths-{}", uuid::Uuid::new_v4()));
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
        assert!(!paths.is_within_workspace(&paths.data_dir.join("neogent.db")));

        // Paths sharing a prefix with the workspace are not inside it.
        let sibling = root.join("workspace2").join("notes.txt");
        assert!(!paths.is_within_workspace(&sibling));

        // Config, assets, and runtime data are protected; workspace files are not.
        assert!(paths.is_protected_config_or_data(Path::new("../config.toml")));
        assert!(paths.is_protected_config_or_data(&paths.config_path()));
        assert!(paths.is_protected_config_or_data(&paths.home_dir.join("mcp.json")));
        assert!(paths.is_protected_config_or_data(&paths.home_dir));
        assert!(paths.is_protected_config_or_data(&paths.data_dir.join("neogent.db")));
        assert!(paths.is_protected_config_or_data(Path::new("../data/neogent.db")));
        assert!(!paths.is_protected_config_or_data(Path::new("notes.txt")));
        assert!(!paths.is_protected_config_or_data(&paths.workspace_dir.join("notes.txt")));
    }

    #[test]
    fn ensure_agent_writable_returns_normalized_path_or_error() {
        let root = std::env::temp_dir().join(format!("neogent-paths-{}", uuid::Uuid::new_v4()));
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

        let absolute_protected = paths.ensure_agent_writable(&paths.data_dir.join("neogent.db"));
        assert!(matches!(
            absolute_protected,
            Err(PathError::OutsideWorkspace { .. })
        ));
    }

    #[test]
    fn ensure_directories_creates_all_three_tiers() {
        let root = std::env::temp_dir().join(format!("neogent-paths-{}", uuid::Uuid::new_v4()));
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
        let paths = AppPaths::from_home(r"C:\Users\Example\.neogent");
        assert!(paths.is_within_workspace(Path::new(r"C:\USERS\EXAMPLE\.NEOGENT\WORKSPACE\a.txt")));
        assert!(!paths.is_within_workspace(Path::new(r"C:\Users\Example\.neogent\config.toml")));
        assert!(
            paths.is_protected_config_or_data(Path::new(r"C:\Users\Example\.neogent\config.toml"))
        );
    }
}
