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
    MessageEdit,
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
    MemoryFilter,
    SkillFilter,
}

impl FieldId {
    pub const SETTINGS_FIELDS: [FieldId; 12] = [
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
        FieldId::MemoryFilter,
        FieldId::SkillFilter,
    ];

    pub const FORM_FIELDS: [FieldId; 14] = [
        FieldId::MessageEdit,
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
        FieldId::MemoryFilter,
        FieldId::SkillFilter,
    ];

    pub fn is_masked(self) -> bool {
        matches!(self, FieldId::ModelApiKey | FieldId::McpToken)
    }

    pub fn max_lines(self) -> usize {
        match self {
            FieldId::Composer => 6,
            FieldId::MessageEdit => 8,
            FieldId::TranslateInput => 5,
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
            FieldId::MessageEdit => "修改提示词…",
            FieldId::ModelProviderName => "可选名称，例如 本地代理 / OpenRouter",
            FieldId::ModelBaseUrl => "https://api.openai.com/v1",
            FieldId::ModelName => "输入模型 ID，多个用逗号分隔",
            FieldId::ModelApiKey => "输入 API Key",
            FieldId::ModelRemoteFilter => "输入关键词筛选拉取到的模型…",
            FieldId::McpServerName => "magpie",
            FieldId::McpEndpoint => "http://127.0.0.1:8787/mcp",
            FieldId::McpToken => "输入 Bearer Token（可选）",
            FieldId::McpAllowedTools => "搜索工具名称或描述…",
            FieldId::TranslateInput => "输入要翻译的文本（不进入主会话历史）",
            FieldId::MemoryFactInput => "输入一条长期记忆",
            FieldId::MemoryFilter => "筛选记忆内容或日期…",
            FieldId::SkillFilter => "搜索技能名称或描述…",
        }
    }

    pub fn element_id(self) -> &'static str {
        match self {
            FieldId::Composer => "composer-input",
            FieldId::MessageEdit => "field-message-edit",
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
            FieldId::MemoryFilter => "field-memory-filter",
            FieldId::SkillFilter => "field-skill-filter",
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
        assert!(FieldId::McpAllowedTools.is_single_line());
        assert_eq!(FieldId::McpAllowedTools.max_lines(), 1);
        assert!(FieldId::MessageEdit.multiline());
        assert_eq!(FieldId::MessageEdit.max_lines(), 8);
        assert_eq!(FieldId::MessageEdit.placeholder(), "修改提示词…");
        assert_eq!(FieldId::MessageEdit.element_id(), "field-message-edit");
        assert!(FieldId::ModelApiKey.is_masked());
        assert!(FieldId::McpToken.is_masked());
        assert!(FieldId::ModelBaseUrl.is_single_line());
        assert!(!FieldId::McpEndpoint.is_masked());
        for (field, placeholder, id) in [
            (
                FieldId::MemoryFilter,
                "筛选记忆内容或日期…",
                "field-memory-filter",
            ),
            (
                FieldId::SkillFilter,
                "搜索技能名称或描述…",
                "field-skill-filter",
            ),
        ] {
            assert!(field.is_single_line());
            assert_eq!(field.max_lines(), 1);
            assert!(!field.is_masked());
            assert_eq!(field.placeholder(), placeholder);
            assert_eq!(field.element_id(), id);
        }
        assert_eq!(FieldId::SETTINGS_FIELDS.len(), 12);
        assert_eq!(FieldId::FORM_FIELDS.len(), 14);
        assert!(FieldId::SETTINGS_FIELDS.contains(&FieldId::MemoryFilter));
        assert!(FieldId::SETTINGS_FIELDS.contains(&FieldId::SkillFilter));
        assert!(FieldId::FORM_FIELDS.contains(&FieldId::MemoryFilter));
        assert!(FieldId::FORM_FIELDS.contains(&FieldId::SkillFilter));
    }
}
