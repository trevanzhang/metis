//! Desktop settings and three-tier local path resolution.
//!
//! Settings are user-editable config and live under `~/.metis/desktop/`
//! (or `$METIS_HOME/desktop/`). Logs/caches later live under
//! `%LOCALAPPDATA%\metis\`.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use metis_core::AppPaths;
use serde::{Deserialize, Serialize};

use crate::platform::windows::display::SavedPlacement;
use crate::platform::windows::hotkey::{DEFAULT_HOTKEY, HotkeyConfig};

pub const PLACEHOLDER_MODEL_NAME: &str = "metis-echo（本地回显）";

/// Persisted UI theme preference (`~/.metis/desktop/settings.json`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemePreference {
    /// Follow the OS appearance (`WindowAppearance`).
    #[default]
    System,
    /// Metis G5 Obsidian Dark (graphite obsidian + silver ceramic accent).
    Obsidian,
    /// Metis G5 Ceramic Light (silver ceramic + obsidian ink accent).
    Ceramic,
}

impl ThemePreference {
    pub const ALL: [ThemePreference; 3] = [
        ThemePreference::System,
        ThemePreference::Obsidian,
        ThemePreference::Ceramic,
    ];

    pub fn label(self) -> &'static str {
        match self {
            ThemePreference::System => "跟随系统",
            ThemePreference::Obsidian => "黑曜石",
            ThemePreference::Ceramic => "银白陶瓷",
        }
    }

    pub fn from_env_override(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "system" | "auto" => Some(ThemePreference::System),
            "obsidian" | "dark" => Some(ThemePreference::Obsidian),
            "ceramic" | "light" => Some(ThemePreference::Ceramic),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DesktopSettings {
    /// Global show/hide hotkey, canonical string like `Alt+Shift+X`.
    pub hotkey: String,
    /// When true the window stays visible when losing focus.
    pub pinned: bool,
    /// Last display used, used as fallback when no foreground anchor exists.
    pub preferred_display: Option<String>,
    /// Recent size/position per display key (`\\.\DISPLAY1` ...).
    pub placements: BTreeMap<String, SavedPlacement>,
    /// Placeholder model name shown in the input bar (no network in Phase 1A).
    pub model_name: String,
    /// UI appearance preference (`system`, `obsidian`, `ceramic`).
    #[serde(default)]
    pub theme: ThemePreference,
}

impl Default for DesktopSettings {
    fn default() -> Self {
        Self {
            hotkey: DEFAULT_HOTKEY.to_string(),
            pinned: false,
            preferred_display: None,
            placements: BTreeMap::new(),
            model_name: PLACEHOLDER_MODEL_NAME.to_string(),
            theme: ThemePreference::default(),
        }
    }
}

impl DesktopSettings {
    /// Normalize deserialized values: an unparsable hotkey falls back to the
    /// default so the app always starts with a usable binding attempt.
    pub fn sanitized(mut self) -> Self {
        let parsed = HotkeyConfig::parse(&self.hotkey)
            .map(|c| c.as_string())
            .unwrap_or_else(|_| DEFAULT_HOTKEY.to_string());
        self.hotkey = parsed;
        if self.model_name.trim().is_empty() {
            self.model_name = PLACEHOLDER_MODEL_NAME.to_string();
        }
        self
    }

    pub fn settings_path(paths: &AppPaths) -> PathBuf {
        paths.home_dir.join("desktop").join("settings.json")
    }

    pub fn load(paths: &AppPaths) -> Self {
        let path = Self::settings_path(paths);
        match fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str::<Self>(&text)
                .map(Self::sanitized)
                .unwrap_or_else(|error| {
                    tracing::warn!(%error, path = %path.display(), "desktop settings unreadable; using defaults");
                    Self::default()
                }),
            Err(_) => Self::default(),
        }
    }

    pub fn save(&self, paths: &AppPaths) -> io::Result<()> {
        let path = Self::settings_path(paths);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(self)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        fs::write(path, json)
    }

    pub fn remember_placement(&mut self, display_key: &str, placement: SavedPlacement) {
        self.placements.insert(display_key.to_string(), placement);
        self.preferred_display = Some(display_key.to_string());
    }

    pub fn placement_for(&self, display_key: &str) -> Option<SavedPlacement> {
        self.placements.get(display_key).copied()
    }
}

/// Resolve the three-tier layout from environment variables via
/// [`AppPaths::resolve`]:
/// - `METIS_HOME` overrides `~/.metis/` (and isolates data under
///   `<METIS_HOME>/data` unless `METIS_DATA_DIR` is set)
/// - `METIS_DATA_DIR` overrides the SQLite data directory
/// - otherwise Windows data lives in `%LOCALAPPDATA%\metis\`
pub fn resolve_app_paths_from_env() -> AppPaths {
    AppPaths::resolve()
}

/// Load settings from either an already resolved home path or the env layout.
pub fn load_from_home(home_dir: &Path) -> DesktopSettings {
    let paths = AppPaths {
        home_dir: home_dir.to_path_buf(),
        workspace_dir: home_dir.join("workspace"),
        data_dir: home_dir.join("data"),
    };
    DesktopSettings::load(&paths)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_home(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "metis-desktop-test-{}-{}-{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn default_settings_use_required_hotkey_and_placeholder_model() {
        let settings = DesktopSettings::default();
        assert_eq!(settings.hotkey, "Alt+Shift+X");
        assert!(!settings.pinned);
        assert!(settings.placements.is_empty());
        assert_eq!(settings.model_name, PLACEHOLDER_MODEL_NAME);
        let clone = settings.clone();
        assert_eq!(settings.sanitized(), clone);
    }

    #[test]
    fn invalid_hotkey_is_sanitized_to_default() {
        let settings = DesktopSettings {
            hotkey: "not a hotkey".into(),
            model_name: "  ".into(),
            ..Default::default()
        }
        .sanitized();
        assert_eq!(settings.hotkey, "Alt+Shift+X");
        assert_eq!(settings.model_name, PLACEHOLDER_MODEL_NAME);

        let settings = DesktopSettings {
            hotkey: "ctrl + alt + space".into(),
            ..Default::default()
        }
        .sanitized();
        assert_eq!(settings.hotkey, "Ctrl+Alt+Space");
    }

    #[test]
    fn settings_roundtrip_with_placements_and_pin() {
        let home = temp_home("roundtrip");
        let paths = AppPaths {
            home_dir: home.clone(),
            workspace_dir: home.join("workspace"),
            data_dir: home.join("data"),
        };
        let mut settings = DesktopSettings {
            pinned: true,
            hotkey: "Win+Shift+X".into(),
            ..Default::default()
        };
        settings.remember_placement(
            "\\\\.\\DISPLAY2",
            SavedPlacement {
                width: 520.0,
                height: 660.0,
                offset_x: 40.0,
                offset_y: 24.0,
            },
        );
        settings.save(&paths).unwrap();
        assert!(DesktopSettings::settings_path(&paths).exists());

        let loaded = DesktopSettings::load(&paths);
        assert_eq!(loaded, settings);
        assert_eq!(
            loaded.placement_for("\\\\.\\DISPLAY2").unwrap().width,
            520.0
        );
        assert_eq!(loaded.preferred_display.as_deref(), Some("\\\\.\\DISPLAY2"));
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn theme_preference_defaults_to_system() {
        assert_eq!(ThemePreference::default(), ThemePreference::System);
        assert_eq!(DesktopSettings::default().theme, ThemePreference::System);
        assert_eq!(
            ThemePreference::ALL,
            [
                ThemePreference::System,
                ThemePreference::Obsidian,
                ThemePreference::Ceramic,
            ]
        );
        assert_eq!(ThemePreference::System.label(), "跟随系统");
        assert_eq!(ThemePreference::Obsidian.label(), "黑曜石");
        assert_eq!(ThemePreference::Ceramic.label(), "银白陶瓷");
    }

    #[test]
    fn theme_preference_roundtrips_through_json() {
        for (preference, encoded) in [
            (ThemePreference::System, "\"system\""),
            (ThemePreference::Obsidian, "\"obsidian\""),
            (ThemePreference::Ceramic, "\"ceramic\""),
        ] {
            let json = serde_json::to_string(&preference).unwrap();
            assert_eq!(json, encoded);
            let decoded: ThemePreference = serde_json::from_str(&json).unwrap();
            assert_eq!(decoded, preference);
        }

        let settings = DesktopSettings {
            theme: ThemePreference::Ceramic,
            ..Default::default()
        };
        let json = serde_json::to_string(&settings).unwrap();
        let decoded: DesktopSettings = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.theme, ThemePreference::Ceramic);

        let settings = DesktopSettings {
            theme: ThemePreference::Obsidian,
            ..Default::default()
        };
        let json = serde_json::to_string(&settings).unwrap();
        let decoded: DesktopSettings = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.theme, ThemePreference::Obsidian);
    }

    #[test]
    fn legacy_settings_without_theme_default_to_system() {
        let legacy = r#"{
            "hotkey": "Ctrl+Alt+Space",
            "pinned": true,
            "model_name": "legacy-model",
            "placements": {}
        }"#;
        let settings: DesktopSettings = serde_json::from_str(legacy).unwrap();
        assert_eq!(settings.theme, ThemePreference::System);
        assert_eq!(settings.hotkey, "Ctrl+Alt+Space");
        assert!(settings.pinned);

        let minimal: DesktopSettings = serde_json::from_str("{}").unwrap();
        assert_eq!(minimal, DesktopSettings::default());
        assert_eq!(minimal.theme, ThemePreference::System);
    }

    #[test]
    fn theme_env_override_parses_aliases_and_ignores_invalid_values() {
        assert_eq!(
            ThemePreference::from_env_override("obsidian"),
            Some(ThemePreference::Obsidian)
        );
        assert_eq!(
            ThemePreference::from_env_override("dark"),
            Some(ThemePreference::Obsidian)
        );
        assert_eq!(
            ThemePreference::from_env_override("ceramic"),
            Some(ThemePreference::Ceramic)
        );
        assert_eq!(
            ThemePreference::from_env_override("light"),
            Some(ThemePreference::Ceramic)
        );
        assert_eq!(
            ThemePreference::from_env_override("system"),
            Some(ThemePreference::System)
        );
        assert_eq!(
            ThemePreference::from_env_override("auto"),
            Some(ThemePreference::System)
        );
        for raw in [
            "Obsidian", "DARK", "Ceramic", " Light ", " SYSTEM ", "Auto", "  dark\t",
        ] {
            assert!(
                ThemePreference::from_env_override(raw).is_some(),
                "mixed-case override {raw:?} should parse"
            );
        }
        assert_eq!(
            ThemePreference::from_env_override("DARK"),
            Some(ThemePreference::Obsidian)
        );
        assert_eq!(
            ThemePreference::from_env_override(" Light "),
            Some(ThemePreference::Ceramic)
        );
        assert_eq!(
            ThemePreference::from_env_override(" SYSTEM "),
            Some(ThemePreference::System)
        );
        for raw in ["", "   ", "midnight", "blue", "obsidian-ish", "128"] {
            assert_eq!(
                ThemePreference::from_env_override(raw),
                None,
                "invalid override {raw:?} should be ignored"
            );
        }
    }

    #[test]
    fn missing_or_corrupt_settings_fall_back_to_defaults() {
        let home = temp_home("corrupt");
        let settings = load_from_home(&home);
        assert_eq!(settings, DesktopSettings::default());

        let path = home.join("desktop").join("settings.json");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "{ not json").unwrap();
        let settings = load_from_home(&home);
        assert_eq!(settings, DesktopSettings::default());

        // Partial JSON fills the rest with defaults.
        fs::write(&path, r#"{"hotkey":"Ctrl+Alt+Space","pinned":true}"#).unwrap();
        let settings = load_from_home(&home);
        assert_eq!(settings.hotkey, "Ctrl+Alt+Space");
        assert!(settings.pinned);
        assert_eq!(settings.model_name, PLACEHOLDER_MODEL_NAME);
        let _ = fs::remove_dir_all(&home);
    }
}
