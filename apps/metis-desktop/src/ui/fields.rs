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
    McpCommand,
    McpCwd,
    McpArg(usize),
    McpEnvKey(usize),
    McpEnvValue(usize),
    McpImportJson,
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

    /// Maximum editable argv / env rows in the desktop form (pre-allocated
    /// `InputState` pool; unused indices never build layouts).
    pub const MAX_MCP_EDIT_ROWS: usize = 64;

    pub fn all_form_fields() -> Vec<FieldId> {
        let mut fields = FieldId::FORM_FIELDS.to_vec();
        fields.extend([FieldId::McpCommand, FieldId::McpCwd, FieldId::McpImportJson]);
        for index in 0..FieldId::MAX_MCP_EDIT_ROWS {
            fields.push(FieldId::McpArg(index));
            fields.push(FieldId::McpEnvKey(index));
            fields.push(FieldId::McpEnvValue(index));
        }
        fields
    }

    pub fn mcp_dynamic_index(self) -> Option<(u8, usize)> {
        match self {
            FieldId::McpArg(index) => Some((0, index)),
            FieldId::McpEnvKey(index) => Some((1, index)),
            FieldId::McpEnvValue(index) => Some((2, index)),
            _ => None,
        }
    }

    pub fn is_mcp_field(self) -> bool {
        matches!(
            self,
            FieldId::McpServerName
                | FieldId::McpEndpoint
                | FieldId::McpToken
                | FieldId::McpAllowedTools
                | FieldId::McpCommand
                | FieldId::McpCwd
                | FieldId::McpArg(_)
                | FieldId::McpEnvKey(_)
                | FieldId::McpEnvValue(_)
                | FieldId::McpImportJson
        )
    }

    pub fn is_masked(self) -> bool {
        matches!(
            self,
            FieldId::ModelApiKey | FieldId::McpToken | FieldId::McpEnvValue(_)
        )
    }

    pub fn max_lines(self) -> usize {
        match self {
            FieldId::Composer => 6,
            FieldId::MessageEdit => 8,
            FieldId::McpImportJson => 8,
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
            FieldId::McpCommand => "npx、uvx、python 或程序完整路径",
            FieldId::McpCwd => "可选：绝对工作目录（如 D:\\work\\mcp）",
            FieldId::McpArg(_) => "单个参数（保留空格、引号或空参数）",
            FieldId::McpEnvKey(_) => "变量名，如 API_TOKEN",
            FieldId::McpEnvValue(_) => "留空保留已保存值；新变量须填写",
            FieldId::McpImportJson => "粘贴 {\"mcpServers\": { ... }} 格式的 JSON 配置",
            FieldId::TranslateInput => "输入要翻译的文本（不进入主会话历史）",
            FieldId::MemoryFactInput => "输入一条长期记忆",
            FieldId::MemoryFilter => "筛选记忆内容或日期…",
            FieldId::SkillFilter => "搜索技能名称或描述…",
        }
    }

    pub fn element_id_shared(self) -> gpui::SharedString {
        if let Some((kind, index)) = self.mcp_dynamic_index() {
            let prefix = match kind {
                0 => "field-mcp-arg-",
                1 => "field-mcp-env-key-",
                _ => "field-mcp-env-value-",
            };
            return gpui::SharedString::from(format!("{prefix}{index}"));
        }
        gpui::SharedString::from(self.element_id())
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
            FieldId::McpCommand => "field-mcp-command",
            FieldId::McpCwd => "field-mcp-cwd",
            FieldId::McpArg(_) => "field-mcp-arg",
            FieldId::McpEnvKey(_) => "field-mcp-env-key",
            FieldId::McpEnvValue(_) => "field-mcp-env-value",
            FieldId::McpImportJson => "field-mcp-import-json",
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
    FieldId::all_form_fields()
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
