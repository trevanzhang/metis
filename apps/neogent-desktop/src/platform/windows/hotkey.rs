//! Global hotkey configuration parsing, debouncing and runtime registration.
//!
//! Pure config logic lives here so it can be tested on any platform. The
//! runtime registration wraps `global-hotkey` and never panics on conflicts:
//! the previous working binding stays registered while the conflict is
//! surfaced to the UI.

use std::fmt;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// Default global hotkey required by the Phase 1A spec.
pub const DEFAULT_HOTKEY: &str = "Alt+Shift+X";
/// Long-press debounce window; real key repeats are also suppressed by
/// `MOD_NOREPEAT` in the underlying implementation.
pub const HOTKEY_DEBOUNCE: Duration = Duration::from_millis(350);

/// Presets offered in the settings card.
pub const HOTKEY_PRESETS: [(&str, &str); 3] = [
    ("默认", DEFAULT_HOTKEY),
    ("Ctrl 组合", "Ctrl+Alt+Space"),
    ("Win 组合", "Win+Shift+X"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum HotkeyKey {
    Letter(char),
    Digit(char),
    Space,
    Function(u8),
}

impl HotkeyKey {
    pub fn label(self) -> String {
        match self {
            HotkeyKey::Letter(c) => c.to_ascii_uppercase().to_string(),
            HotkeyKey::Digit(c) => c.to_string(),
            HotkeyKey::Space => "Space".into(),
            HotkeyKey::Function(n) => format!("F{n}"),
        }
    }
}

/// Canonical display order: Win, Ctrl, Alt, Shift. This keeps all documented
/// presets (`Alt+Shift+X`, `Ctrl+Alt+Space`, `Win+Shift+X`) stable.
const MOD_ORDER: [&str; 4] = ["Win", "Ctrl", "Alt", "Shift"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct HotkeyConfig {
    pub win: bool,
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub key: HotkeyKey,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HotkeyParseError {
    Empty,
    MissingModifier,
    MissingKey,
    DuplicateModifier(String),
    DuplicateKey,
    UnknownToken(String),
}

impl fmt::Display for HotkeyParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HotkeyParseError::Empty => write!(f, "请输入快捷键组合，例如 Alt+Shift+X"),
            HotkeyParseError::MissingModifier => {
                write!(f, "快捷键至少需要一个修饰键（Ctrl / Alt / Shift / Win）")
            }
            HotkeyParseError::MissingKey => write!(f, "快捷键缺少主按键，例如 X 或 Space"),
            HotkeyParseError::DuplicateModifier(m) => write!(f, "修饰键重复：{m}"),
            HotkeyParseError::DuplicateKey => write!(f, "只能包含一个主按键"),
            HotkeyParseError::UnknownToken(t) => write!(f, "不支持的按键：{t}"),
        }
    }
}

impl std::error::Error for HotkeyParseError {}

impl HotkeyConfig {
    pub fn parse(input: &str) -> Result<Self, HotkeyParseError> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err(HotkeyParseError::Empty);
        }
        let mut win = false;
        let mut ctrl = false;
        let mut alt = false;
        let mut shift = false;
        let mut key: Option<HotkeyKey> = None;

        for raw in trimmed.split('+') {
            let token = raw.trim();
            if token.is_empty() {
                return Err(HotkeyParseError::UnknownToken(raw.to_string()));
            }
            let lower = token.to_ascii_lowercase();
            let is_modifier = match lower.as_str() {
                "win" | "super" | "meta" | "cmd" | "windows" => {
                    if win {
                        return Err(HotkeyParseError::DuplicateModifier("Win".into()));
                    }
                    win = true;
                    true
                }
                "ctrl" | "control" => {
                    if ctrl {
                        return Err(HotkeyParseError::DuplicateModifier("Ctrl".into()));
                    }
                    ctrl = true;
                    true
                }
                "alt" | "option" => {
                    if alt {
                        return Err(HotkeyParseError::DuplicateModifier("Alt".into()));
                    }
                    alt = true;
                    true
                }
                "shift" => {
                    if shift {
                        return Err(HotkeyParseError::DuplicateModifier("Shift".into()));
                    }
                    shift = true;
                    true
                }
                _ => false,
            };
            if is_modifier {
                continue;
            }
            if key.is_some() {
                return Err(HotkeyParseError::DuplicateKey);
            }
            key = Some(parse_key_token(token)?);
        }

        if !(win || ctrl || alt || shift) {
            return Err(HotkeyParseError::MissingModifier);
        }
        let key = key.ok_or(HotkeyParseError::MissingKey)?;
        Ok(Self {
            win,
            ctrl,
            alt,
            shift,
            key,
        })
    }

    pub fn as_string(self) -> String {
        let mut parts = Vec::new();
        let flags = [self.win, self.ctrl, self.alt, self.shift];
        for (name, enabled) in MOD_ORDER.iter().zip(flags) {
            if enabled {
                parts.push((*name).to_string());
            }
        }
        parts.push(self.key.label());
        parts.join("+")
    }

    /// Build a config from GPUI keystroke fields captured in the settings card.
    pub fn from_keystroke(
        ctrl: bool,
        alt: bool,
        shift: bool,
        win: bool,
        key: &str,
    ) -> Result<Self, HotkeyParseError> {
        if !(win || ctrl || alt || shift) {
            return Err(HotkeyParseError::MissingModifier);
        }
        let lower = key.trim().to_ascii_lowercase();
        let parsed_key = match lower.as_str() {
            "space" => HotkeyKey::Space,
            _ => parse_key_token(&lower)?,
        };
        Ok(Self {
            win,
            ctrl,
            alt,
            shift,
            key: parsed_key,
        })
    }

    pub fn modifier_count(self) -> usize {
        self.win as usize + self.ctrl as usize + self.alt as usize + self.shift as usize
    }
}

fn parse_key_token(token: &str) -> Result<HotkeyKey, HotkeyParseError> {
    let lower = token.to_ascii_lowercase();
    if lower == "space" {
        return Ok(HotkeyKey::Space);
    }
    if let Some(rest) = lower.strip_prefix('f')
        && let Ok(n) = rest.parse::<u8>()
        && (1..=12).contains(&n)
    {
        return Ok(HotkeyKey::Function(n));
    }
    let chars: Vec<char> = token.chars().collect();
    if chars.len() == 1 {
        let c = chars[0].to_ascii_uppercase();
        if c.is_ascii_alphabetic() {
            return Ok(HotkeyKey::Letter(c));
        }
        if c.is_ascii_digit() {
            return Ok(HotkeyKey::Digit(c));
        }
    }
    Err(HotkeyParseError::UnknownToken(token.to_string()))
}

/// Ignore key repeats / long presses: only the first `Pressed` event inside
/// the debounce window triggers a toggle.
#[derive(Debug, Clone)]
pub struct HotkeyDebouncer {
    window: Duration,
    last_trigger: Option<Instant>,
}

impl Default for HotkeyDebouncer {
    fn default() -> Self {
        Self {
            window: HOTKEY_DEBOUNCE,
            last_trigger: None,
        }
    }
}

impl HotkeyDebouncer {
    pub fn new(window: Duration) -> Self {
        Self {
            window,
            last_trigger: None,
        }
    }

    pub fn should_trigger(&mut self, now: Instant, pressed: bool) -> bool {
        if !pressed {
            return false;
        }
        if let Some(last) = self.last_trigger
            && now.saturating_duration_since(last) < self.window
        {
            return false;
        }
        self.last_trigger = Some(now);
        true
    }

    pub fn reset(&mut self) {
        self.last_trigger = None;
    }
}

/// Human-readable reason for a failed registration, pure for testing.
pub fn describe_registration_failure(
    already_registered: bool,
    raw_os_error: Option<i32>,
    fallback: &str,
) -> String {
    if already_registered || raw_os_error == Some(1409) {
        "该快捷键已被其他程序占用，请更换组合键".to_string()
    } else if let Some(code) = raw_os_error {
        format!("注册快捷键失败（系统错误 {code}）")
    } else if !fallback.is_empty() {
        fallback.to_string()
    } else {
        "注册快捷键失败".to_string()
    }
}

#[cfg(target_os = "windows")]
mod runtime {
    use super::*;
    use global_hotkey::hotkey::{Code, HotKey, Modifiers};
    use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum HotkeyStatus {
        Registered(HotkeyConfig),
        Conflict {
            wanted: HotkeyConfig,
            active: Option<HotkeyConfig>,
            reason: String,
        },
        Error {
            wanted: HotkeyConfig,
            reason: String,
        },
    }

    impl HotkeyStatus {
        pub fn is_conflict(&self) -> bool {
            matches!(self, HotkeyStatus::Conflict { .. })
        }

        pub fn is_error(&self) -> bool {
            matches!(self, HotkeyStatus::Error { .. })
        }

        pub fn active(&self) -> Option<HotkeyConfig> {
            match self {
                HotkeyStatus::Registered(config) => Some(*config),
                HotkeyStatus::Conflict { active, .. } => *active,
                HotkeyStatus::Error { .. } => None,
            }
        }

        pub fn wanted(&self) -> HotkeyConfig {
            match self {
                HotkeyStatus::Registered(c)
                | HotkeyStatus::Conflict { wanted: c, .. }
                | HotkeyStatus::Error { wanted: c, .. } => *c,
            }
        }

        pub fn warning(&self) -> Option<String> {
            match self {
                HotkeyStatus::Registered(_) => None,
                HotkeyStatus::Conflict {
                    wanted,
                    active,
                    reason,
                } => Some(match active {
                    Some(active) => format!(
                        "{}：{}；当前继续使用 {}",
                        wanted.as_string(),
                        reason,
                        active.as_string()
                    ),
                    None => format!("{}：{}", wanted.as_string(), reason),
                }),
                HotkeyStatus::Error { wanted, reason } => {
                    Some(format!("{}：{}", wanted.as_string(), reason))
                }
            }
        }
    }

    fn to_modifiers(config: HotkeyConfig) -> Modifiers {
        let mut mods = Modifiers::empty();
        if config.ctrl {
            mods |= Modifiers::CONTROL;
        }
        if config.alt {
            mods |= Modifiers::ALT;
        }
        if config.shift {
            mods |= Modifiers::SHIFT;
        }
        if config.win {
            mods |= Modifiers::SUPER;
        }
        mods
    }

    fn to_code(key: HotkeyKey) -> Option<Code> {
        let code = match key {
            HotkeyKey::Space => Code::Space,
            HotkeyKey::Letter(c) => match c.to_ascii_uppercase() {
                'A' => Code::KeyA,
                'B' => Code::KeyB,
                'C' => Code::KeyC,
                'D' => Code::KeyD,
                'E' => Code::KeyE,
                'F' => Code::KeyF,
                'G' => Code::KeyG,
                'H' => Code::KeyH,
                'I' => Code::KeyI,
                'J' => Code::KeyJ,
                'K' => Code::KeyK,
                'L' => Code::KeyL,
                'M' => Code::KeyM,
                'N' => Code::KeyN,
                'O' => Code::KeyO,
                'P' => Code::KeyP,
                'Q' => Code::KeyQ,
                'R' => Code::KeyR,
                'S' => Code::KeyS,
                'T' => Code::KeyT,
                'U' => Code::KeyU,
                'V' => Code::KeyV,
                'W' => Code::KeyW,
                'X' => Code::KeyX,
                'Y' => Code::KeyY,
                'Z' => Code::KeyZ,
                _ => return None,
            },
            HotkeyKey::Digit(c) => match c {
                '0' => Code::Digit0,
                '1' => Code::Digit1,
                '2' => Code::Digit2,
                '3' => Code::Digit3,
                '4' => Code::Digit4,
                '5' => Code::Digit5,
                '6' => Code::Digit6,
                '7' => Code::Digit7,
                '8' => Code::Digit8,
                '9' => Code::Digit9,
                _ => return None,
            },
            HotkeyKey::Function(n) => match n {
                1 => Code::F1,
                2 => Code::F2,
                3 => Code::F3,
                4 => Code::F4,
                5 => Code::F5,
                6 => Code::F6,
                7 => Code::F7,
                8 => Code::F8,
                9 => Code::F9,
                10 => Code::F10,
                11 => Code::F11,
                12 => Code::F12,
                _ => return None,
            },
        };
        Some(code)
    }

    pub fn to_global_hotkey(config: HotkeyConfig) -> Option<HotKey> {
        let code = to_code(config.key)?;
        Some(HotKey::new(Some(to_modifiers(config)), code))
    }

    fn classify_error(error: &global_hotkey::Error) -> (bool, Option<i32>, String) {
        let already = matches!(error, global_hotkey::Error::AlreadyRegistered(_));
        let mut raw = None;
        if let global_hotkey::Error::OsError(os) = error {
            raw = os.raw_os_error();
        }
        (already, raw, error.to_string())
    }

    /// Owns the platform hotkey manager. Must be constructed and dropped on
    /// the main (message-loop) thread.
    pub struct HotkeyController {
        manager: Option<GlobalHotKeyManager>,
        active: Option<HotkeyConfig>,
        status: HotkeyStatus,
    }

    impl HotkeyController {
        pub fn new(initial: &str) -> Self {
            let manager = GlobalHotKeyManager::new().ok();
            let mut controller = Self {
                manager,
                active: None,
                status: HotkeyStatus::Error {
                    wanted: HotkeyConfig::parse(initial).unwrap_or_else(|_| {
                        HotkeyConfig::parse(DEFAULT_HOTKEY).expect("default hotkey parses")
                    }),
                    reason: "无法初始化全局快捷键管理器".into(),
                },
            };
            if controller.manager.is_none() {
                return controller;
            }
            if let Ok(config) = HotkeyConfig::parse(initial) {
                controller.apply(config);
            } else {
                controller.status = HotkeyStatus::Error {
                    wanted: HotkeyConfig::parse(DEFAULT_HOTKEY).expect("default hotkey parses"),
                    reason: "已保存的快捷键配置无效，已回退提示".into(),
                };
                let fallback = HotkeyConfig::parse(DEFAULT_HOTKEY).expect("default hotkey parses");
                controller.apply(fallback);
            }
            controller
        }

        pub fn status(&self) -> &HotkeyStatus {
            &self.status
        }

        pub fn active(&self) -> Option<HotkeyConfig> {
            self.active
        }

        /// Try to register `config`. On success the previous binding is
        /// unregistered. On conflict/failure the previous binding (if any)
        /// stays active and the conflict is reported through the status.
        pub fn apply(&mut self, config: HotkeyConfig) -> HotkeyStatus {
            let Some(manager) = self.manager.as_ref() else {
                self.status = HotkeyStatus::Error {
                    wanted: config,
                    reason: "快捷键管理器不可用".into(),
                };
                return self.status.clone();
            };
            if self.active == Some(config) {
                self.status = HotkeyStatus::Registered(config);
                return self.status.clone();
            }
            let Some(hotkey) = to_global_hotkey(config) else {
                self.status = HotkeyStatus::Error {
                    wanted: config,
                    reason: "不支持的按键".into(),
                };
                return self.status.clone();
            };
            match manager.register(hotkey) {
                Ok(()) => {
                    if let Some(previous) = self.active.take()
                        && let Some(prev_hotkey) = to_global_hotkey(previous)
                    {
                        let _ = manager.unregister(prev_hotkey);
                    }
                    self.active = Some(config);
                    self.status = HotkeyStatus::Registered(config);
                }
                Err(error) => {
                    let (already, raw, fallback) = classify_error(&error);
                    let reason = describe_registration_failure(already, raw, &fallback);
                    self.status = HotkeyStatus::Conflict {
                        wanted: config,
                        active: self.active,
                        reason,
                    };
                }
            }
            self.status.clone()
        }

        /// Unregister the active hotkey; called on real quit.
        pub fn shutdown(&mut self) {
            if let Some(manager) = self.manager.as_ref()
                && let Some(active) = self.active.take()
                && let Some(hotkey) = to_global_hotkey(active)
            {
                let _ = manager.unregister(hotkey);
            }
        }
    }

    impl Drop for HotkeyController {
        fn drop(&mut self) {
            if let Some(manager) = self.manager.as_ref()
                && let Some(active) = self.active.take()
                && let Some(hotkey) = to_global_hotkey(active)
            {
                let _ = manager.unregister(hotkey);
            }
        }
    }

    /// Forward `WM_HOTKEY` events from `global-hotkey` into the app event
    /// channel. The manager itself must stay on the main thread.
    pub fn spawn_hotkey_pump(
        sender: tokio::sync::mpsc::UnboundedSender<crate::platform::PlatformEvent>,
    ) {
        let receiver = GlobalHotKeyEvent::receiver().clone();
        let _ = std::thread::Builder::new()
            .name("neogent-hotkey".into())
            .spawn(move || {
                while let Ok(event) = receiver.recv() {
                    if event.state() == HotKeyState::Pressed {
                        let _ = sender.send(crate::platform::PlatformEvent::HotkeyPressed {
                            at: Instant::now(),
                        });
                    }
                }
            });
    }
}

#[cfg(target_os = "windows")]
pub use runtime::{HotkeyController, HotkeyStatus, spawn_hotkey_pump, to_global_hotkey};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_and_presets_parse_and_roundtrip() {
        let default = HotkeyConfig::parse(DEFAULT_HOTKEY).unwrap();
        assert_eq!(default.as_string(), "Alt+Shift+X");
        assert!(default.alt && default.shift && !default.ctrl && !default.win);
        assert_eq!(default.key, HotkeyKey::Letter('X'));

        for (_, preset) in HOTKEY_PRESETS {
            let parsed = HotkeyConfig::parse(preset).unwrap();
            assert_eq!(parsed.as_string(), preset);
        }

        let ctrl_alt_space = HotkeyConfig::parse("Ctrl+Alt+Space").unwrap();
        assert_eq!(ctrl_alt_space.key, HotkeyKey::Space);
        assert_eq!(ctrl_alt_space.as_string(), "Ctrl+Alt+Space");

        let win_shift = HotkeyConfig::parse("Win+Shift+X").unwrap();
        assert!(win_shift.win && win_shift.shift);
        assert_eq!(win_shift.as_string(), "Win+Shift+X");
    }

    #[test]
    fn parsing_is_case_and_space_insensitive_and_canonicalizes_order() {
        let parsed = HotkeyConfig::parse("  shift + alt + x  ").unwrap();
        assert_eq!(parsed.as_string(), "Alt+Shift+X");

        let aliases = HotkeyConfig::parse("control + option + super + f5").unwrap();
        assert!(aliases.ctrl && aliases.alt && aliases.win);
        assert_eq!(aliases.key, HotkeyKey::Function(5));
        assert_eq!(aliases.as_string(), "Win+Ctrl+Alt+F5");

        let digit = HotkeyConfig::parse("Ctrl+Shift+1").unwrap();
        assert_eq!(digit.key, HotkeyKey::Digit('1'));
        assert_eq!(digit.as_string(), "Ctrl+Shift+1");
    }

    #[test]
    fn invalid_combinations_report_specific_errors() {
        assert_eq!(HotkeyConfig::parse(""), Err(HotkeyParseError::Empty));
        assert_eq!(
            HotkeyConfig::parse("Shift+Alt"),
            Err(HotkeyParseError::MissingKey)
        );
        assert_eq!(
            HotkeyConfig::parse("X"),
            Err(HotkeyParseError::MissingModifier)
        );
        assert_eq!(
            HotkeyConfig::parse("Ctrl+Ctrl+X"),
            Err(HotkeyParseError::DuplicateModifier("Ctrl".into()))
        );
        assert_eq!(
            HotkeyConfig::parse("Ctrl+X+Y"),
            Err(HotkeyParseError::DuplicateKey)
        );
        assert!(matches!(
            HotkeyConfig::parse("Ctrl+吧"),
            Err(HotkeyParseError::UnknownToken(_))
        ));
        assert!(matches!(
            HotkeyConfig::parse("Ctrl+F13"),
            Err(HotkeyParseError::UnknownToken(_))
        ));
    }

    #[test]
    fn keystroke_capture_builds_config_and_requires_modifier() {
        let cfg = HotkeyConfig::from_keystroke(true, true, false, false, "k").unwrap();
        assert_eq!(cfg.as_string(), "Ctrl+Alt+K");
        let cfg = HotkeyConfig::from_keystroke(false, false, false, true, "space").unwrap();
        assert!(cfg.win);
        assert_eq!(cfg.as_string(), "Win+Space");
        assert_eq!(
            HotkeyConfig::from_keystroke(false, false, false, false, "k"),
            Err(HotkeyParseError::MissingModifier)
        );
    }

    #[test]
    fn debouncer_ignores_long_press_repeats_and_release() {
        let mut debouncer = HotkeyDebouncer::new(Duration::from_millis(350));
        let start = Instant::now();
        assert!(debouncer.should_trigger(start, true));
        assert!(!debouncer.should_trigger(start + Duration::from_millis(80), true));
        assert!(!debouncer.should_trigger(start + Duration::from_millis(200), true));
        assert!(!debouncer.should_trigger(start + Duration::from_millis(500), false));
        assert!(debouncer.should_trigger(start + Duration::from_millis(500), true));
        assert!(!debouncer.should_trigger(start + Duration::from_millis(510), true));
        debouncer.reset();
        assert!(debouncer.should_trigger(start + Duration::from_millis(520), true));
    }

    #[test]
    fn registration_failures_are_described_without_panicking() {
        assert!(describe_registration_failure(true, None, "").contains("其他程序占用"));
        assert!(describe_registration_failure(false, Some(1409), "").contains("其他程序占用"));
        assert!(describe_registration_failure(false, Some(5), "").contains("系统错误 5"));
        assert_eq!(
            describe_registration_failure(false, None, "fallback"),
            "fallback"
        );
    }
}
