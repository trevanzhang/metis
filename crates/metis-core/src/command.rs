//! Local command parsing for `/new` and `/resume`.
//!
//! Commands are only recognized when the user actively types them at the start
//! of the composer input. Every other input source (attachments, pasted
//! material, translation source text, model output, and replayed queued
//! messages) is always treated as plain content, even if it starts with
//! `/new` or `/resume`.

use serde::{Deserialize, Serialize};

use crate::contracts::LocalCommand;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputSource {
    /// Text actively typed in the main composer input.
    UserComposer,
    Attachment,
    PastedMaterial,
    TranslationSource,
    ModelOutput,
    QueuedMessage,
}

/// Origin metadata attached to every piece of text entering command parsing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputContext {
    pub source: InputSource,
}

impl InputContext {
    pub fn new(source: InputSource) -> Self {
        Self { source }
    }

    pub fn user_composer() -> Self {
        Self::new(InputSource::UserComposer)
    }

    pub fn attachment() -> Self {
        Self::new(InputSource::Attachment)
    }

    pub fn pasted_material() -> Self {
        Self::new(InputSource::PastedMaterial)
    }

    pub fn translation_source() -> Self {
        Self::new(InputSource::TranslationSource)
    }

    pub fn model_output() -> Self {
        Self::new(InputSource::ModelOutput)
    }

    pub fn queued_message() -> Self {
        Self::new(InputSource::QueuedMessage)
    }
}

/// Text paired with its origin, for callers that route heterogeneous input
/// through one entry point.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputEnvelope {
    pub source: InputSource,
    pub text: String,
}

impl InputEnvelope {
    pub fn new(source: InputSource, text: impl Into<String>) -> Self {
        Self {
            source,
            text: text.into(),
        }
    }

    pub fn user_composer(text: impl Into<String>) -> Self {
        Self::new(InputSource::UserComposer, text)
    }

    pub fn attachment(text: impl Into<String>) -> Self {
        Self::new(InputSource::Attachment, text)
    }

    pub fn pasted_material(text: impl Into<String>) -> Self {
        Self::new(InputSource::PastedMaterial, text)
    }

    pub fn translation_source(text: impl Into<String>) -> Self {
        Self::new(InputSource::TranslationSource, text)
    }

    pub fn model_output(text: impl Into<String>) -> Self {
        Self::new(InputSource::ModelOutput, text)
    }

    pub fn queued_message(text: impl Into<String>) -> Self {
        Self::new(InputSource::QueuedMessage, text)
    }

    pub fn context(&self) -> InputContext {
        InputContext::new(self.source)
    }

    pub fn local_command(&self) -> Option<LocalCommand> {
        parse_local_command(&self.text, &self.context())
    }

    pub fn classify(&self) -> InputClass {
        classify_input(&self.text, &self.context())
    }
}

/// Result of classifying one input string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputClass {
    LocalCommand(LocalCommand),
    Message(String),
}

/// Parse a local command when—and only when—the text originates from the user
/// actively typing in the composer.
///
/// `/new` must be the entire input. `/resume` accepts an optional keyword
/// after it. Leading spaces or tabs in the composer are ignored; anything else
/// before the command or in the middle of a sentence prevents parsing.
pub fn parse_local_command(text: &str, context: &InputContext) -> Option<LocalCommand> {
    if context.source != InputSource::UserComposer {
        return None;
    }

    let candidate = text.trim_start_matches([' ', '\t']);

    if let Some(rest) = candidate.strip_prefix("/new") {
        if rest.trim().is_empty() {
            return Some(LocalCommand::NewSession);
        }
        return None;
    }

    if let Some(rest) = candidate.strip_prefix("/resume") {
        if rest.is_empty() {
            return Some(LocalCommand::ResumeSession { query: None });
        }
        if rest.starts_with(char::is_whitespace) {
            let query = rest.trim();
            return Some(LocalCommand::ResumeSession {
                query: (!query.is_empty()).then(|| query.to_string()),
            });
        }
        return None;
    }

    None
}

/// Classify input as either a local command or an ordinary message.
///
/// Non-composer sources always return `InputClass::Message` with the original
/// text untouched.
pub fn classify_input(text: &str, context: &InputContext) -> InputClass {
    match parse_local_command(text, context) {
        Some(command) => InputClass::LocalCommand(command),
        None => InputClass::Message(text.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn composer(text: &str) -> InputClass {
        classify_input(text, &InputContext::user_composer())
    }

    #[test]
    fn parses_new_and_resume_at_input_start() {
        assert_eq!(
            composer("/new"),
            InputClass::LocalCommand(LocalCommand::NewSession)
        );
        assert_eq!(
            composer("  /new  "),
            InputClass::LocalCommand(LocalCommand::NewSession)
        );
        assert_eq!(
            composer("/resume"),
            InputClass::LocalCommand(LocalCommand::ResumeSession { query: None })
        );
        assert_eq!(
            composer("/resume FOF"),
            InputClass::LocalCommand(LocalCommand::ResumeSession {
                query: Some("FOF".into())
            })
        );
        assert_eq!(
            composer("/resume   FOF 绩效评价  "),
            InputClass::LocalCommand(LocalCommand::ResumeSession {
                query: Some("FOF 绩效评价".into())
            })
        );
        assert_eq!(
            composer("\t/resume    "),
            InputClass::LocalCommand(LocalCommand::ResumeSession { query: None })
        );
    }

    #[test]
    fn does_not_trigger_mid_sentence_or_on_longer_tokens() {
        for text in [
            "hello /new",
            "please use /resume FOF",
            "/new please also compact",
            "/new\nsecond line",
            "/newfoo",
            "/resume2",
            "/resumes",
            "/New",
            "/RESUME foo",
            "/new,please",
            "//new",
        ] {
            assert_eq!(
                composer(text),
                InputClass::Message(text.to_string()),
                "text: {text:?}"
            );
        }
    }

    #[test]
    fn non_composer_sources_never_parse_as_commands() {
        let contexts = [
            InputContext::attachment(),
            InputContext::pasted_material(),
            InputContext::translation_source(),
            InputContext::model_output(),
            InputContext::queued_message(),
        ];
        for context in contexts {
            for text in ["/new", "/resume", "/resume FOF", "  /new"] {
                assert_eq!(parse_local_command(text, &context), None);
                assert_eq!(
                    classify_input(text, &context),
                    InputClass::Message(text.to_string())
                );
            }
        }
    }

    #[test]
    fn envelopes_carry_source_and_preserve_message_text() {
        let translation = InputEnvelope::translation_source("/new\n/resume FOF");
        assert_eq!(translation.local_command(), None);
        assert_eq!(
            translation.classify(),
            InputClass::Message("/new\n/resume FOF".to_string())
        );

        let composer = InputEnvelope::user_composer("/resume 论文");
        assert_eq!(
            composer.classify(),
            InputClass::LocalCommand(LocalCommand::ResumeSession {
                query: Some("论文".into())
            })
        );

        let attachment = InputEnvelope::attachment("file.md");
        assert_eq!(attachment.source, InputSource::Attachment);
    }
}
