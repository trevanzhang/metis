//! Text field identifiers and display/masking helpers for the unified
//! composer + settings + translation form fields.
//!
//! GPUI 0.2.2 allows only one `EntityInputHandler` on the view. The view routes
//! all IME/text input to `active_field`; every field keeps its own
//! [`super::input::InputState`], cached layout and window bounds.

use super::input::InputState;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FieldId {
    Composer,
    ModelProviderName,
    ModelBaseUrl,
    ModelName,
    ModelApiKey,
    ModelRemoteFilter,
    McpServerName,
    McpEndpoint,
    McpToken,
    McpAllowedTools,
    TranslateInput,
    MemoryFactInput,
}

impl FieldId {
    pub const SETTINGS_FIELDS: [FieldId; 10] = [
        FieldId::ModelProviderName,
        FieldId::ModelBaseUrl,
        FieldId::ModelName,
        FieldId::ModelApiKey,
        FieldId::ModelRemoteFilter,
        FieldId::McpServerName,
        FieldId::McpEndpoint,
        FieldId::McpToken,
        FieldId::McpAllowedTools,
        FieldId::MemoryFactInput,
    ];

    pub const FORM_FIELDS: [FieldId; 11] = [
        FieldId::ModelProviderName,
        FieldId::ModelBaseUrl,
        FieldId::ModelName,
        FieldId::ModelApiKey,
        FieldId::ModelRemoteFilter,
        FieldId::McpServerName,
        FieldId::McpEndpoint,
        FieldId::McpToken,
        FieldId::McpAllowedTools,
        FieldId::TranslateInput,
        FieldId::MemoryFactInput,
    ];

    pub fn is_masked(self) -> bool {
        matches!(self, FieldId::ModelApiKey | FieldId::McpToken)
    }

    pub fn max_lines(self) -> usize {
        match self {
            FieldId::Composer => 6,
            FieldId::TranslateInput => 5,
            FieldId::McpAllowedTools => 2,
            _ => 1,
        }
    }

    pub fn multiline(self) -> bool {
        self.max_lines() > 1
    }

    pub fn is_single_line(self) -> bool {
        !self.multiline()
    }

    pub fn placeholder(self) -> &'static str {
        match self {
            FieldId::Composer => "随心输入",
            FieldId::ModelProviderName => "可选名称，例如 本地代理 / OpenRouter",
            FieldId::ModelBaseUrl => "https://api.openai.com/v1",
            FieldId::ModelName => "输入模型 ID（支持逗号分隔，回车添加）",
            FieldId::ModelApiKey => "sk-…（保存在 Windows 凭据管理器）",
            FieldId::ModelRemoteFilter => "输入关键词筛选拉取到的模型…",
            FieldId::McpServerName => "magpie",
            FieldId::McpEndpoint => "http://127.0.0.1:8787/mcp",
            FieldId::McpToken => "可选 Bearer Token（保存在 Windows 凭据管理器）",
            FieldId::McpAllowedTools => "web_search, web_fetch",
            FieldId::TranslateInput => "输入要翻译的文本（不进入主会话历史）",
            FieldId::MemoryFactInput => {
                "输入一条长期记忆，例如：回复保持简体中文，技术术语保留英文"
            }
        }
    }

    pub fn element_id(self) -> &'static str {
        match self {
            FieldId::Composer => "composer-input",
            FieldId::ModelProviderName => "field-model-provider-name",
            FieldId::ModelBaseUrl => "field-model-base-url",
            FieldId::ModelName => "field-model-name",
            FieldId::ModelApiKey => "field-model-api-key",
            FieldId::ModelRemoteFilter => "field-model-remote-filter",
            FieldId::McpServerName => "field-mcp-server-name",
            FieldId::McpEndpoint => "field-mcp-endpoint",
            FieldId::McpToken => "field-mcp-token",
            FieldId::McpAllowedTools => "field-mcp-allowed-tools",
            FieldId::TranslateInput => "field-translate-input",
            FieldId::MemoryFactInput => "field-memory-fact-input",
        }
    }
}

/// Visual text for a field: masked fields render one bullet per character.
pub fn display_text(content: &str, masked: bool) -> String {
    if masked {
        content.chars().map(|_| '•').collect()
    } else {
        content.to_string()
    }
}

/// Map a byte offset in the real content to a byte offset in the display text.
pub fn display_byte_for_content(content: &str, byte: usize, masked: bool) -> usize {
    if !masked {
        return crate::ui::text_layout::clamp_to_char_boundary(content, byte);
    }
    let clamped = crate::ui::text_layout::clamp_to_char_boundary(content, byte.min(content.len()));
    let chars = content[..clamped].chars().count();
    chars * '•'.len_utf8()
}

/// Map a byte offset in the display text back to a byte offset in the content.
pub fn content_byte_for_display(content: &str, display_byte: usize, masked: bool) -> usize {
    if !masked {
        return crate::ui::text_layout::clamp_to_char_boundary(content, display_byte);
    }
    let bullet_len = '•'.len_utf8();
    let total_chars = content.chars().count();
    let char_index = (display_byte / bullet_len).min(total_chars);
    content
        .char_indices()
        .nth(char_index)
        .map(|(index, _)| index)
        .unwrap_or(content.len())
}

pub fn empty_form_fields() -> Vec<(FieldId, InputState)> {
    FieldId::FORM_FIELDS
        .iter()
        .map(|field| (*field, InputState::new()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masking_maps_utf8_offsets_by_character() {
        let content = "ab😀中";
        let masked = display_text(content, true);
        assert_eq!(masked, "••••");
        let after_emoji = "ab😀".len();
        let display = display_byte_for_content(content, after_emoji, true);
        assert_eq!(display, 3 * 3);
        assert_eq!(
            content_byte_for_display(content, display, true),
            after_emoji
        );
        assert_eq!(
            content_byte_for_display(content, display_text(content, true).len(), true),
            content.len()
        );
        assert_eq!(display_text(content, false), content);
        assert_eq!(
            display_byte_for_content(content, after_emoji, false),
            after_emoji
        );
    }

    #[test]
    fn field_capabilities_match_layout() {
        assert!(FieldId::Composer.multiline());
        assert!(FieldId::TranslateInput.multiline());
        assert!(FieldId::McpAllowedTools.multiline());
        assert!(FieldId::ModelApiKey.is_masked());
        assert!(FieldId::McpToken.is_masked());
        assert!(FieldId::ModelBaseUrl.is_single_line());
        assert!(!FieldId::McpEndpoint.is_masked());
    }
}
