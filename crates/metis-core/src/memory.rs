//! File-first two-layer memory plus host-side audit and undo history.
//!
//! Memory lives in plain Markdown under the Metis home directory:
//!
//! - `SOUL.md`: editable persona and long-term preferences.
//! - `MEMORY.md`: compact one-line-per-fact index, newest first.
//! - `memory/<topic>.md`: longer topic notes loaded on demand.
//! - `memory/journal/YYYY-MM.md`: monthly journals.
//!
//! Host-initiated additions, removals, and Agent edits are recorded in
//! `data_dir/memory-history.json` so the user can undo the last memory change.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::contracts::AppPaths;

/// Default initial content of `MEMORY.md`.
pub const DEFAULT_MEMORY_HEADER: &str =
    "# Memory\n\nOne line per fact, newest first. Longer notes go in memory/<topic>.md.\n";
/// Maximum bytes of `SOUL.md` included in the system prompt.
pub const MAX_SOUL_PROMPT_BYTES: usize = 8 * 1024;
/// Maximum bytes of `MEMORY.md` included in the system prompt.
pub const MAX_MEMORY_PROMPT_BYTES: usize = 16 * 1024;
/// Maximum number of audit entries retained in `memory-history.json`.
pub const MAX_HISTORY_ENTRIES: usize = 200;

/// Who performed a memory mutation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryActor {
    User,
    Agent,
    Undo,
}

/// A single bullet fact parsed from `MEMORY.md`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryFact {
    pub raw_line: String,
    pub date: Option<String>,
    pub text: String,
}

/// One audit entry in `memory-history.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryHistoryEntry {
    pub id: String,
    pub at: DateTime<Utc>,
    pub actor: MemoryActor,
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub before_content: String,
    pub after_content: String,
    pub undoable: bool,
}

/// Truncated memory files prepared for prompt assembly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryPromptSnapshot {
    pub soul: Option<String>,
    pub memory_index: Option<String>,
    pub topic_files: Vec<String>,
    pub journal_files: Vec<String>,
}

/// Errors returned by memory validation and store operations.
#[derive(Debug, Error)]
pub enum MemoryError {
    #[error("failed to access {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("potential secret detected in memory content: {reason}")]
    SecretDetected { reason: String },
    #[error(
        "refusing to wipe memory index: {existing_facts} existing facts, only {remaining_facts} remaining"
    )]
    AccidentalWipe {
        existing_facts: usize,
        remaining_facts: usize,
    },
    #[error("fact not found: {query}")]
    FactNotFound { query: String },
    #[error("ambiguous fact query {query} matched {matches} facts")]
    AmbiguousFact { query: String, matches: usize },
    #[error("nothing to undo")]
    NothingToUndo,
    #[error("fact text is empty")]
    EmptyFact,
}

/// Parse bullet facts from `MEMORY.md` content.
///
/// Fact lines start with `- ` or `* ` (after optional leading whitespace). An
/// optional leading `YYYY-MM-DD` date token is extracted, supporting
/// `2026-12-31 text`, `2026-12-31: text`, and `2026-12-31\u{ff1a}text`.
pub fn parse_memory_facts(content: &str) -> Vec<MemoryFact> {
    let mut facts = Vec::new();
    for line in content.lines() {
        let raw_line = line.trim();
        let Some(rest) = raw_line
            .strip_prefix("- ")
            .or_else(|| raw_line.strip_prefix("* "))
        else {
            continue;
        };
        let rest = rest.trim();
        if rest.is_empty() {
            continue;
        }
        let (date, text) = match split_leading_date(rest) {
            Some((date, remainder)) => (Some(date.to_string()), remainder.trim().to_string()),
            None => (None, rest.to_string()),
        };
        facts.push(MemoryFact {
            raw_line: raw_line.to_string(),
            date,
            text,
        });
    }
    facts
}

/// Compute added and removed fact lines between two memory documents.
///
/// Returned lines are trimmed raw lines in their original order. Duplicate
/// lines are matched by multiplicity.
pub fn diff_fact_lines(before: &str, after: &str) -> (Vec<String>, Vec<String>) {
    let before_facts = parse_memory_facts(before);
    let after_facts = parse_memory_facts(after);

    let mut after_counts: HashMap<&str, usize> = HashMap::new();
    for fact in &after_facts {
        *after_counts.entry(fact.raw_line.as_str()).or_insert(0) += 1;
    }
    let mut removed = Vec::new();
    for fact in &before_facts {
        if let Some(count) = after_counts.get_mut(fact.raw_line.as_str())
            && *count > 0
        {
            *count -= 1;
            continue;
        }
        removed.push(fact.raw_line.clone());
    }

    let mut before_counts: HashMap<&str, usize> = HashMap::new();
    for fact in &before_facts {
        *before_counts.entry(fact.raw_line.as_str()).or_insert(0) += 1;
    }
    let mut added = Vec::new();
    for fact in &after_facts {
        if let Some(count) = before_counts.get_mut(fact.raw_line.as_str())
            && *count > 0
        {
            *count -= 1;
            continue;
        }
        added.push(fact.raw_line.clone());
    }

    (added, removed)
}

/// Detect credentials or other secrets in memory content.
///
/// Returns a human-readable reason without echoing the secret value.
pub fn detect_potential_secret(content: &str, extra_secrets: &[String]) -> Option<String> {
    for secret in extra_secrets {
        if secret.len() >= 8 && content.contains(secret.as_str()) {
            return Some("matches a configured secret value".to_string());
        }
    }
    if detect_pem_private_key(content) {
        return Some("contains a PEM private key".to_string());
    }
    if has_prefixed_token(content, "sk-", 16, is_key_token_char) {
        return Some("looks like an OpenAI or Anthropic API key (sk-...)".to_string());
    }
    if has_prefixed_token(content, "github_pat_", 16, is_key_token_char)
        || has_prefixed_token(content, "ghp_", 16, is_key_token_char)
        || has_prefixed_token(content, "gho_", 16, is_key_token_char)
    {
        return Some("looks like a GitHub token".to_string());
    }
    if detect_aws_access_key(content) {
        return Some("looks like an AWS access key".to_string());
    }
    if has_prefixed_token(content, "AIza", 16, is_key_token_char) {
        return Some("looks like a Google API key".to_string());
    }
    if detect_bearer_token(content) {
        return Some("looks like a Bearer token".to_string());
    }
    None
}

/// Validate content before an Agent writes a memory file.
///
/// Secrets are always rejected. When `is_index_file` is true and the existing
/// index had at least three facts, the write is rejected if fewer than half of
/// the existing fact lines survive, protecting against accidental wipes.
pub fn validate_agent_memory_write(
    before: Option<&str>,
    after: &str,
    is_index_file: bool,
    extra_secrets: &[String],
) -> Result<(), MemoryError> {
    if let Some(reason) = detect_potential_secret(after, extra_secrets) {
        return Err(MemoryError::SecretDetected { reason });
    }
    if is_index_file && let Some(before) = before {
        let existing_facts = parse_memory_facts(before);
        if existing_facts.len() >= 3 {
            let after_facts = parse_memory_facts(after);
            let mut remaining_counts: HashMap<&str, usize> = HashMap::new();
            for fact in &after_facts {
                *remaining_counts.entry(fact.raw_line.as_str()).or_insert(0) += 1;
            }
            let mut retained = 0usize;
            for fact in &existing_facts {
                if let Some(count) = remaining_counts.get_mut(fact.raw_line.as_str())
                    && *count > 0
                {
                    *count -= 1;
                    retained += 1;
                }
            }
            if retained * 2 < existing_facts.len() {
                return Err(MemoryError::AccidentalWipe {
                    existing_facts: existing_facts.len(),
                    remaining_facts: retained,
                });
            }
        }
    }
    Ok(())
}

fn split_leading_date(text: &str) -> Option<(&str, &str)> {
    let bytes = text.as_bytes();
    if bytes.len() < 10 || !text.is_char_boundary(10) {
        return None;
    }
    let candidate = &text[..10];
    if !is_date_token(candidate) {
        return None;
    }
    let rest = &text[10..];
    match rest.chars().next() {
        None => Some((candidate, "")),
        Some(character)
            if character.is_whitespace() || character == ':' || character == '\u{ff1a}' =>
        {
            let remainder =
                rest.trim_start_matches(|c: char| c.is_whitespace() || c == ':' || c == '\u{ff1a}');
            Some((candidate, remainder))
        }
        _ => None,
    }
}

fn is_date_token(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 10
        && bytes[0..4].iter().all(u8::is_ascii_digit)
        && bytes[4] == b'-'
        && bytes[5..7].iter().all(u8::is_ascii_digit)
        && bytes[7] == b'-'
        && bytes[8..10].iter().all(u8::is_ascii_digit)
}

fn is_key_token_char(character: char) -> bool {
    character.is_ascii_alphanumeric() || character == '_' || character == '-'
}

fn is_token_prefix_boundary(content: &str, index: usize) -> bool {
    content[..index]
        .chars()
        .next_back()
        .is_none_or(|character| {
            !(character.is_ascii_alphanumeric() || matches!(character, '_' | '-' | '/' | '\\'))
        })
}

fn has_prefixed_token(
    content: &str,
    prefix: &str,
    min_following: usize,
    allowed: fn(char) -> bool,
) -> bool {
    for (index, _) in content.match_indices(prefix) {
        if !is_token_prefix_boundary(content, index) {
            continue;
        }
        let following = content[index + prefix.len()..]
            .chars()
            .take_while(|character| allowed(*character))
            .take(min_following)
            .count();
        if following >= min_following {
            return true;
        }
    }
    false
}

fn detect_aws_access_key(content: &str) -> bool {
    for (index, _) in content.match_indices("AKIA") {
        if !is_token_prefix_boundary(content, index) {
            continue;
        }
        let rest = &content[index + 4..];
        let bytes = rest.as_bytes();
        if bytes.len() < 16 {
            continue;
        }
        let body_ok = bytes[..16]
            .iter()
            .all(|byte| byte.is_ascii_digit() || byte.is_ascii_uppercase());
        if !body_ok {
            continue;
        }
        let next_is_alphanumeric = bytes
            .get(16)
            .is_some_and(|byte| byte.is_ascii_alphanumeric());
        if !next_is_alphanumeric {
            return true;
        }
    }
    false
}

fn detect_pem_private_key(content: &str) -> bool {
    for (index, _) in content.match_indices("-----BEGIN ") {
        let rest = &content[index..];
        let header: String = rest
            .chars()
            .take(120)
            .take_while(|character| *character != '\n')
            .collect();
        if header.contains("PRIVATE KEY-----") {
            return true;
        }
    }
    false
}

fn detect_bearer_token(content: &str) -> bool {
    for index in find_ascii_case_insensitive(content, "bearer") {
        if !is_token_prefix_boundary(content, index) {
            continue;
        }
        let rest = &content[index + 6..];
        let mut chars = rest.chars().peekable();
        if !chars
            .peek()
            .is_some_and(|character| character.is_whitespace())
        {
            continue;
        }
        while chars
            .peek()
            .is_some_and(|character| character.is_whitespace())
        {
            chars.next();
        }
        let token_len = chars
            .take_while(|&character| {
                !character.is_whitespace()
                    && !matches!(
                        character,
                        '"' | '\'' | '`' | ')' | ',' | ';' | '<' | '>' | '}'
                    )
            })
            .count();
        if token_len >= 16 {
            return true;
        }
    }
    false
}

fn find_ascii_case_insensitive(content: &str, needle: &str) -> Vec<usize> {
    let haystack = content.as_bytes();
    let needle = needle.as_bytes();
    if needle.is_empty() || haystack.len() < needle.len() {
        return Vec::new();
    }
    let mut matches = Vec::new();
    for index in 0..=(haystack.len() - needle.len()) {
        if haystack[index..index + needle.len()].eq_ignore_ascii_case(needle) {
            matches.push(index);
        }
    }
    matches
}

/// File-first memory store rooted at an [`AppPaths`] layout.
#[derive(Debug, Clone)]
pub struct MemoryStore {
    paths: AppPaths,
}

impl MemoryStore {
    /// Create a store for the given layout without touching the filesystem.
    pub fn new(paths: AppPaths) -> Self {
        Self { paths }
    }

    /// Create the memory, journal, skills, and data directories and seed
    /// `MEMORY.md` when it does not exist yet.
    pub fn ensure_layout(&self) -> Result<(), MemoryError> {
        for dir in [
            self.paths.home_dir.clone(),
            self.paths.memory_dir(),
            self.paths.memory_journal_dir(),
            self.paths.skills_dir(),
            self.paths.data_dir.clone(),
        ] {
            std::fs::create_dir_all(&dir)
                .map_err(|source| MemoryError::Io { path: dir, source })?;
        }
        let index_path = self.paths.memory_index_path();
        if !index_path.exists() {
            atomic_write(&index_path, DEFAULT_MEMORY_HEADER)?;
        }
        Ok(())
    }

    /// Read `SOUL.md`, returning `None` when missing or blank.
    pub fn read_soul(&self) -> Option<String> {
        let content = std::fs::read_to_string(self.paths.soul_path()).ok()?;
        let trimmed = content.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    }

    /// Read `MEMORY.md`, returning an empty string when missing.
    pub fn read_memory_index(&self) -> String {
        std::fs::read_to_string(self.paths.memory_index_path()).unwrap_or_default()
    }

    /// Parse the facts currently in `MEMORY.md`.
    pub fn list_facts(&self) -> Vec<MemoryFact> {
        parse_memory_facts(&self.read_memory_index())
    }

    /// Sorted `.md` filenames directly inside `memory/`.
    pub fn list_topics(&self) -> Vec<String> {
        list_markdown_files(&self.paths.memory_dir())
    }

    /// Sorted newest-first `.md` filenames inside `memory/journal/`.
    pub fn list_journals(&self) -> Vec<String> {
        let mut files = list_markdown_files(&self.paths.memory_journal_dir());
        files.sort_by(|left, right| right.cmp(left));
        files
    }

    /// Load prompt-facing memory content truncated to safe byte budgets.
    pub fn load_prompt_snapshot(&self) -> MemoryPromptSnapshot {
        let soul = self
            .read_soul()
            .map(|soul| truncate_utf8(&soul, MAX_SOUL_PROMPT_BYTES).to_string());
        let index = self.read_memory_index();
        let memory_index = if index.trim().is_empty() {
            None
        } else {
            Some(truncate_utf8(&index, MAX_MEMORY_PROMPT_BYTES).to_string())
        };
        MemoryPromptSnapshot {
            soul,
            memory_index,
            topic_files: self.list_topics(),
            journal_files: self.list_journals(),
        }
    }

    /// Format the `<soul>` and `<memory>` prompt sections.
    ///
    /// Returns `None` when there is no soul, no memory index file or content,
    /// and no topic files.
    pub fn format_prompt_section(&self) -> Option<String> {
        let soul = self.read_soul();
        let index = self.read_memory_index();
        let topics = self.list_topics();
        let index_exists = self.paths.memory_index_path().exists();
        if soul.is_none() && index.trim().is_empty() && topics.is_empty() && !index_exists {
            return None;
        }

        let mut section = String::new();
        if let Some(soul) = &soul {
            section.push_str("<soul>\n");
            section.push_str(truncate_utf8(soul, MAX_SOUL_PROMPT_BYTES).trim_end());
            section.push_str("\n</soul>\n\n");
        }

        section.push_str("<memory>\n");
        section.push_str(&format!(
            "Memory index: {}\n",
            self.paths.memory_index_path().display()
        ));
        section.push_str(&format!(
            "Memory directory: {}\n",
            self.paths.memory_dir().display()
        ));
        section.push('\n');
        let index_trimmed = index.trim();
        if index_trimmed.is_empty() {
            section.push_str("MEMORY.md is currently empty.\n");
        } else {
            section.push_str(truncate_utf8(&index, MAX_MEMORY_PROMPT_BYTES).trim_end());
            section.push('\n');
        }
        section.push('\n');

        section.push_str("Topic files:\n");
        if topics.is_empty() {
            section.push_str("- none\n");
        } else {
            for topic in &topics {
                section.push_str(&format!("- memory/{topic}\n"));
            }
        }
        section.push('\n');

        section.push_str("Rules:\n");
        section
            .push_str("- One line per fact, newest first; longer notes go in memory/<topic>.md.\n");
        section.push_str("- Date new lines as `- YYYY-MM-DD <fact>`.\n");
        section.push_str("- Never store secrets, tokens, passwords, or private keys in memory.\n");
        section.push_str(
            "- When updating MEMORY.md, use builtin__edit_file so existing facts stay intact.\n",
        );
        section.push_str("</memory>");
        Some(section)
    }

    /// Add one fact to `MEMORY.md` using today's UTC date.
    pub fn add_fact(
        &self,
        fact_text: &str,
        actor: MemoryActor,
    ) -> Result<MemoryHistoryEntry, MemoryError> {
        let today = Utc::now().format("%Y-%m-%d").to_string();
        self.add_fact_with_date(fact_text, actor, &today)
    }

    /// Add one fact with an explicit date, for deterministic tests.
    pub fn add_fact_with_date(
        &self,
        fact_text: &str,
        actor: MemoryActor,
        date: &str,
    ) -> Result<MemoryHistoryEntry, MemoryError> {
        let mut text = fact_text.trim();
        if let Some(stripped) = text.strip_prefix("- ").or_else(|| text.strip_prefix("* ")) {
            text = stripped.trim();
        }
        if text.is_empty() {
            return Err(MemoryError::EmptyFact);
        }
        if let Some(reason) = detect_potential_secret(text, &[]) {
            return Err(MemoryError::SecretDetected { reason });
        }

        let line = if split_leading_date(text).is_some() {
            format!("- {text}")
        } else {
            let fallback_date;
            let date = if date.trim().is_empty() {
                fallback_date = Utc::now().format("%Y-%m-%d").to_string();
                fallback_date.as_str()
            } else {
                date.trim()
            };
            format!("- {date} {text}")
        };

        let before_content = self.read_memory_index();
        let base_content = if before_content.trim().is_empty() {
            DEFAULT_MEMORY_HEADER.to_string()
        } else {
            before_content.clone()
        };
        let after_content = insert_fact_line(&base_content, &line);

        atomic_write(&self.paths.memory_index_path(), &after_content)?;

        let (added, removed) = diff_fact_lines(&before_content, &after_content);
        let entry = MemoryHistoryEntry {
            id: Uuid::new_v4().to_string(),
            at: Utc::now(),
            actor,
            added,
            removed,
            before_content,
            after_content,
            undoable: true,
        };
        self.append_history(&entry)?;
        Ok(entry)
    }

    /// Remove a single fact from `MEMORY.md` by exact raw line or unique
    /// case-insensitive substring.
    pub fn forget_fact(
        &self,
        target: &str,
        actor: MemoryActor,
    ) -> Result<MemoryHistoryEntry, MemoryError> {
        let query = target.trim().to_string();
        if query.is_empty() {
            return Err(MemoryError::FactNotFound { query });
        }
        let before_content = self.read_memory_index();
        let facts = parse_memory_facts(&before_content);

        let exact: Vec<&MemoryFact> = facts.iter().filter(|fact| fact.raw_line == query).collect();
        let matched: Vec<&MemoryFact> = if exact.is_empty() {
            let needle = query.to_lowercase();
            facts
                .iter()
                .filter(|fact| fact.raw_line.to_lowercase().contains(&needle))
                .collect()
        } else {
            exact
        };

        if matched.is_empty() {
            return Err(MemoryError::FactNotFound { query });
        }
        if matched.len() > 1 {
            return Err(MemoryError::AmbiguousFact {
                query,
                matches: matched.len(),
            });
        }

        let fact = matched[0];
        let Some(after_content) = remove_fact_line(&before_content, &fact.raw_line) else {
            return Err(MemoryError::FactNotFound { query });
        };
        atomic_write(&self.paths.memory_index_path(), &after_content)?;

        let (added, removed) = diff_fact_lines(&before_content, &after_content);
        let entry = MemoryHistoryEntry {
            id: Uuid::new_v4().to_string(),
            at: Utc::now(),
            actor,
            added,
            removed,
            before_content,
            after_content,
            undoable: true,
        };
        self.append_history(&entry)?;
        Ok(entry)
    }

    /// Record a memory write performed outside the host helpers (for example
    /// by the Agent through file tools).
    pub fn record_external_write(
        &self,
        before: &str,
        after: &str,
        actor: MemoryActor,
    ) -> Result<Option<MemoryHistoryEntry>, MemoryError> {
        let (added, removed) = diff_fact_lines(before, after);
        if added.is_empty() && removed.is_empty() && before == after {
            return Ok(None);
        }
        let entry = MemoryHistoryEntry {
            id: Uuid::new_v4().to_string(),
            at: Utc::now(),
            actor,
            added,
            removed,
            before_content: before.to_string(),
            after_content: after.to_string(),
            undoable: true,
        };
        self.append_history(&entry)?;
        Ok(Some(entry))
    }

    /// Return up to `limit` history entries, newest first.
    pub fn history(&self, limit: usize) -> Vec<MemoryHistoryEntry> {
        if limit == 0 {
            return Vec::new();
        }
        let mut entries = self.load_history();
        entries.truncate(limit);
        entries
    }

    /// Restore the `before_content` of the newest undoable history entry.
    pub fn undo_last_change(&self) -> Result<MemoryHistoryEntry, MemoryError> {
        let mut entries = self.load_history();
        let Some(index) = entries.iter().position(|entry| entry.undoable) else {
            return Err(MemoryError::NothingToUndo);
        };
        let target = entries[index].clone();
        let current = self.read_memory_index();
        atomic_write(&self.paths.memory_index_path(), &target.before_content)?;

        entries[index].undoable = false;
        let (added, removed) = diff_fact_lines(&current, &target.before_content);
        let undo_entry = MemoryHistoryEntry {
            id: Uuid::new_v4().to_string(),
            at: Utc::now(),
            actor: MemoryActor::Undo,
            added,
            removed,
            before_content: current,
            after_content: target.before_content.clone(),
            undoable: false,
        };
        entries.insert(0, undo_entry.clone());
        entries.truncate(MAX_HISTORY_ENTRIES);
        self.save_history(&entries)?;
        Ok(undo_entry)
    }

    fn load_history(&self) -> Vec<MemoryHistoryEntry> {
        let Ok(content) = std::fs::read_to_string(self.paths.memory_history_path()) else {
            return Vec::new();
        };
        serde_json::from_str(&content).unwrap_or_default()
    }

    fn save_history(&self, entries: &[MemoryHistoryEntry]) -> Result<(), MemoryError> {
        let path = self.paths.memory_history_path();
        let json = serde_json::to_string_pretty(entries).map_err(|error| MemoryError::Io {
            path: path.clone(),
            source: std::io::Error::other(error),
        })?;
        atomic_write(&path, &json)
    }

    fn append_history(&self, entry: &MemoryHistoryEntry) -> Result<(), MemoryError> {
        let mut entries = self.load_history();
        entries.insert(0, entry.clone());
        entries.truncate(MAX_HISTORY_ENTRIES);
        self.save_history(&entries)
    }
}

fn insert_fact_line(content: &str, line: &str) -> String {
    let normalized = content.replace("\r\n", "\n").replace('\r', "\n");
    let mut lines: Vec<String> = normalized.lines().map(ToString::to_string).collect();
    let bullet_index = lines.iter().position(|current| {
        let trimmed = current.trim_start();
        trimmed.starts_with("- ") || trimmed.starts_with("* ")
    });
    if let Some(index) = bullet_index {
        lines.insert(index, line.to_string());
    } else {
        while lines
            .last()
            .is_some_and(|current| current.trim().is_empty())
        {
            lines.pop();
        }
        if !lines.is_empty() {
            lines.push(String::new());
        }
        lines.push(line.to_string());
    }
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

fn remove_fact_line(content: &str, raw_line: &str) -> Option<String> {
    let mut removed = false;
    let mut out = String::new();
    for segment in content.split_inclusive('\n') {
        let line = segment.trim_end_matches(&['\r', '\n'][..]);
        if !removed && line.trim() == raw_line {
            removed = true;
            continue;
        }
        out.push_str(segment);
    }
    if removed { Some(out) } else { None }
}

fn list_markdown_files(dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let is_file = std::fs::metadata(&path)
            .map(|metadata| metadata.is_file())
            .unwrap_or(false);
        if !is_file {
            continue;
        }
        let extension_matches = path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extension.eq_ignore_ascii_case("md"));
        if !extension_matches {
            continue;
        }
        if let Some(name) = path.file_name().and_then(|name| name.to_str()) {
            names.push(name.to_string());
        }
    }
    names.sort();
    names
}

fn truncate_utf8(value: &str, max_bytes: usize) -> &str {
    if value.len() <= max_bytes {
        return value;
    }
    let mut end = max_bytes;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    &value[..end]
}

fn atomic_write(path: &Path, content: &str) -> Result<(), MemoryError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|source| MemoryError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("file");
    let temp_name = format!(".{file_name}.{}.tmp", Uuid::new_v4());
    let temp_path = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(temp_name),
        _ => PathBuf::from(temp_name),
    };
    {
        let mut file = std::fs::File::create(&temp_path).map_err(|source| MemoryError::Io {
            path: temp_path.clone(),
            source,
        })?;
        if let Err(source) = file
            .write_all(content.as_bytes())
            .and_then(|_| file.sync_all())
        {
            let _ = std::fs::remove_file(&temp_path);
            return Err(MemoryError::Io {
                path: temp_path,
                source,
            });
        }
    }
    if std::fs::rename(&temp_path, path).is_err() {
        let _ = std::fs::remove_file(path);
        if let Err(source) = std::fs::rename(&temp_path, path) {
            let _ = std::fs::remove_file(&temp_path);
            return Err(MemoryError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_paths() -> AppPaths {
        let root = std::env::temp_dir().join(format!("metis-memory-{}", Uuid::new_v4()));
        AppPaths::from_home(root)
    }

    fn cleanup(paths: &AppPaths) {
        let _ = std::fs::remove_dir_all(&paths.home_dir);
    }

    #[test]
    fn parses_facts_with_dates_and_variants() {
        let content = "# Memory\n\n- 2026-12-31 first fact\n  * 2026-01-02\u{ff1a}fullwidth colon\n- 2026-03-04: ascii colon\n* plain fact\n- no date here\nnot a bullet\n-\n";
        let facts = parse_memory_facts(content);
        assert_eq!(facts.len(), 5);
        assert_eq!(facts[0].raw_line, "- 2026-12-31 first fact");
        assert_eq!(facts[0].date.as_deref(), Some("2026-12-31"));
        assert_eq!(facts[0].text, "first fact");
        assert_eq!(facts[1].raw_line, "* 2026-01-02\u{ff1a}fullwidth colon");
        assert_eq!(facts[1].date.as_deref(), Some("2026-01-02"));
        assert_eq!(facts[1].text, "fullwidth colon");
        assert_eq!(facts[2].date.as_deref(), Some("2026-03-04"));
        assert_eq!(facts[2].text, "ascii colon");
        assert_eq!(facts[3].date, None);
        assert_eq!(facts[3].text, "plain fact");
        assert_eq!(facts[4].date, None);
        assert_eq!(facts[4].text, "no date here");
    }

    #[test]
    fn diff_fact_lines_preserves_order_and_multiplicity() {
        let before = "- 2026-01-01 a\n- 2026-01-02 b\n- 2026-01-03 c\n- dup\n- dup\n";
        let after = "- 2026-01-02 b\n- 2026-01-01 a\n- 2026-01-04 d\n- dup\n";
        let (added, removed) = diff_fact_lines(before, after);
        assert_eq!(added, vec!["- 2026-01-04 d"]);
        assert_eq!(removed, vec!["- 2026-01-03 c", "- dup"]);

        let (added_empty, removed_empty) = diff_fact_lines(before, before);
        assert!(added_empty.is_empty());
        assert!(removed_empty.is_empty());
    }

    #[test]
    fn detects_real_secrets_and_ignores_benign_text() {
        let extras = vec!["super-secret-value".to_string()];
        let positives = [
            "key sk-proj-abcdefghijklmnopqrstuvwxyz1234567890",
            "sk-ant-api03-abcdefghijklmnopqrstuvwxyz123456",
            "sk-1234567890abcdef1234567890abcdef",
            "ghp_1234567890abcdefghijklmnopqrstuvwxyz",
            "github_pat_11ABCDEFG_abcdefghijklmnopqrstuvwxyz",
            "AKIAIOSFODNN7EXAMPLE",
            "AIzaSyA1234567890abcdefghijklmnopqrstuv",
            "-----BEGIN RSA PRIVATE KEY-----\nMIIE...",
            "Authorization: Bearer abcdefghijklmnopqrstuvwxyz",
        ];
        for positive in positives {
            assert!(
                detect_potential_secret(positive, &[]).is_some(),
                "expected secret in: {positive}"
            );
        }
        assert!(detect_potential_secret("token super-secret-value", &extras).is_some());
        assert!(detect_potential_secret("short abc", &["abc".to_string()]).is_none());

        let negatives = [
            "User prefers concise answers in Chinese.",
            "The task-list is long and risk-free.",
            "Visit https://example.com/docs/memory?page=2 for details.",
            "Deploy date is 2026-12-31 and path is C:\\Users\\example\\.metis\\workspace\\notes.md",
            "Saved to C:\\skills\\sk-very-long-directory-name\\notes.md",
            "\u{4eca}\u{5929}\u{5929}\u{6c14}\u{5f88}\u{597d}\u{ff0c}\u{8bb0}\u{4f4f}\u{660e}\u{5929}\u{5f00}\u{4f1a}",
            "Bearer short",
            "AKIA123",
        ];
        for negative in negatives {
            assert!(
                detect_potential_secret(negative, &[]).is_none(),
                "unexpected secret in: {negative}"
            );
        }
    }

    #[test]
    fn validates_agent_writes_against_secrets_and_wipes() {
        let before = "# Memory\n\n- 2026-01-01 one\n- 2026-01-02 two\n- 2026-01-03 three\n- 2026-01-04 four\n";
        let wiped = "# Memory\n\n- 2026-01-01 one\n";
        let error = validate_agent_memory_write(Some(before), wiped, true, &[])
            .expect_err("should reject wipe");
        assert!(matches!(
            error,
            MemoryError::AccidentalWipe {
                existing_facts: 4,
                remaining_facts: 1
            }
        ));

        let half = "# Memory\n\n- 2026-01-01 one\n- 2026-01-02 two\n";
        assert!(validate_agent_memory_write(Some(before), half, true, &[]).is_ok());
        // Index-file guard applies only to the index flag.
        assert!(validate_agent_memory_write(Some(before), wiped, false, &[]).is_ok());
        // Fewer than three existing facts never trigger the wipe guard.
        let small_before = "- a\n- b\n";
        assert!(validate_agent_memory_write(Some(small_before), "", true, &[]).is_ok());

        let secret_after = "- key sk-ant-api03-abcdefghijklmnopqrstuvwxyz123456";
        let error = validate_agent_memory_write(Some(before), secret_after, false, &[])
            .expect_err("should reject secret");
        assert!(matches!(error, MemoryError::SecretDetected { .. }));
    }

    #[test]
    fn ensure_layout_seeds_header_once() {
        let paths = temp_paths();
        let store = MemoryStore::new(paths.clone());
        store.ensure_layout().expect("layout");
        assert!(paths.home_dir.is_dir());
        assert!(paths.memory_dir().is_dir());
        assert!(paths.memory_journal_dir().is_dir());
        assert!(paths.skills_dir().is_dir());
        assert!(paths.data_dir.is_dir());
        assert_eq!(
            std::fs::read_to_string(paths.memory_index_path()).unwrap(),
            DEFAULT_MEMORY_HEADER
        );

        std::fs::write(paths.memory_index_path(), "# Custom\n- 2026-01-01 keep\n").unwrap();
        store.ensure_layout().expect("layout again");
        assert_eq!(
            std::fs::read_to_string(paths.memory_index_path()).unwrap(),
            "# Custom\n- 2026-01-01 keep\n"
        );
        cleanup(&paths);
    }

    #[test]
    fn add_fact_inserts_newest_first_and_records_history() {
        let paths = temp_paths();
        let store = MemoryStore::new(paths.clone());
        store.ensure_layout().unwrap();

        let first = store
            .add_fact_with_date("  - first fact  ", MemoryActor::User, "2026-01-01")
            .unwrap();
        assert_eq!(first.added, vec!["- 2026-01-01 first fact"]);
        assert!(first.removed.is_empty());
        assert!(first.undoable);

        let second = store
            .add_fact_with_date("2026-02-02 already dated", MemoryActor::User, "1999-01-01")
            .unwrap();
        assert_eq!(second.added, vec!["- 2026-02-02 already dated"]);

        let content = store.read_memory_index();
        assert!(content.starts_with("# Memory\n\nOne line per fact"));
        let facts = store.list_facts();
        assert_eq!(facts.len(), 2);
        assert_eq!(facts[0].text, "already dated");
        assert_eq!(facts[0].date.as_deref(), Some("2026-02-02"));
        assert_eq!(facts[1].text, "first fact");

        let history = store.history(10);
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].id, second.id);
        assert_eq!(history[1].id, first.id);

        let empty = store
            .add_fact_with_date("   ", MemoryActor::User, "2026-01-01")
            .unwrap_err();
        assert!(matches!(empty, MemoryError::EmptyFact));
        let secret = store
            .add_fact_with_date(
                "sk-ant-api03-abcdefghijklmnopqrstuvwxyz123456",
                MemoryActor::User,
                "2026-01-01",
            )
            .unwrap_err();
        assert!(matches!(secret, MemoryError::SecretDetected { .. }));
        cleanup(&paths);
    }

    #[test]
    fn forget_fact_handles_exact_substring_ambiguous_and_missing() {
        let paths = temp_paths();
        let store = MemoryStore::new(paths.clone());
        store.ensure_layout().unwrap();
        store
            .add_fact_with_date("likes tea", MemoryActor::User, "2026-01-01")
            .unwrap();
        store
            .add_fact_with_date("likes coffee", MemoryActor::User, "2026-01-02")
            .unwrap();
        store
            .add_fact_with_date("uses Rust", MemoryActor::User, "2026-01-03")
            .unwrap();

        let error = store.forget_fact("likes", MemoryActor::User).unwrap_err();
        assert!(matches!(
            error,
            MemoryError::AmbiguousFact { matches: 2, .. }
        ));

        let removed = store.forget_fact("coffee", MemoryActor::User).unwrap();
        assert_eq!(removed.removed, vec!["- 2026-01-02 likes coffee"]);
        assert_eq!(store.list_facts().len(), 2);

        let exact = store
            .forget_fact("- 2026-01-03 uses Rust", MemoryActor::User)
            .unwrap();
        assert_eq!(exact.removed, vec!["- 2026-01-03 uses Rust"]);

        let missing = store
            .forget_fact("nonexistent", MemoryActor::User)
            .unwrap_err();
        assert!(matches!(missing, MemoryError::FactNotFound { .. }));
        let blank = store.forget_fact("   ", MemoryActor::User).unwrap_err();
        assert!(matches!(blank, MemoryError::FactNotFound { .. }));
        cleanup(&paths);
    }

    #[test]
    fn record_external_write_and_history_limits() {
        let paths = temp_paths();
        let store = MemoryStore::new(paths.clone());
        store.ensure_layout().unwrap();

        let before = store.read_memory_index();
        assert!(
            store
                .record_external_write(&before, &before, MemoryActor::Agent)
                .unwrap()
                .is_none()
        );

        let mut after = before.clone();
        after.push_str("- 2026-05-05 added by agent\n");
        let entry = store
            .record_external_write(&before, &after, MemoryActor::Agent)
            .unwrap()
            .expect("entry");
        assert_eq!(entry.added, vec!["- 2026-05-05 added by agent"]);
        assert_eq!(store.history(5).len(), 1);

        // Content change without fact change is still recorded.
        let reformatted = after.replace('\n', "\r\n");
        let reformat_entry = store
            .record_external_write(&after, &reformatted, MemoryActor::Agent)
            .unwrap()
            .expect("formatting entry");
        assert!(reformat_entry.added.is_empty());
        assert!(reformat_entry.removed.is_empty());
        assert_eq!(store.history(1).len(), 1);

        for index in 0..(MAX_HISTORY_ENTRIES + 5) {
            store
                .add_fact_with_date(
                    &format!("fact number {index}"),
                    MemoryActor::User,
                    "2026-06-06",
                )
                .unwrap();
        }
        let all = store.history(1000);
        assert_eq!(all.len(), MAX_HISTORY_ENTRIES);
        assert_eq!(store.history(0).len(), 0);

        // Corrupt history degrades to empty without panicking.
        std::fs::write(paths.memory_history_path(), "not json").unwrap();
        assert!(store.history(10).is_empty());
        assert!(matches!(
            store.undo_last_change().unwrap_err(),
            MemoryError::NothingToUndo
        ));
        cleanup(&paths);
    }

    #[test]
    fn undo_restores_previous_content_and_marks_entries_used() {
        let paths = temp_paths();
        let store = MemoryStore::new(paths.clone());
        store.ensure_layout().unwrap();
        let initial = store.read_memory_index();

        store
            .add_fact_with_date("first", MemoryActor::User, "2026-01-01")
            .unwrap();
        let after_first = store.read_memory_index();
        store
            .add_fact_with_date("second", MemoryActor::User, "2026-01-02")
            .unwrap();

        let undo = store.undo_last_change().unwrap();
        assert_eq!(undo.actor, MemoryActor::Undo);
        assert!(!undo.undoable);
        assert_eq!(store.read_memory_index(), after_first);

        let history = store.history(10);
        assert_eq!(history[0].actor, MemoryActor::Undo);
        assert_eq!(history[0].removed, vec!["- 2026-01-02 second"]);
        assert_eq!(history[1].added, vec!["- 2026-01-02 second"]);
        assert!(!history[1].undoable);

        let undo2 = store.undo_last_change().unwrap();
        assert_eq!(undo2.actor, MemoryActor::Undo);
        assert_eq!(store.read_memory_index(), initial);

        assert!(matches!(
            store.undo_last_change().unwrap_err(),
            MemoryError::NothingToUndo
        ));
        cleanup(&paths);
    }

    #[test]
    fn prompt_snapshot_and_section_format_budgets() {
        let paths = temp_paths();
        let store = MemoryStore::new(paths.clone());
        assert!(store.format_prompt_section().is_none());

        store.ensure_layout().unwrap();
        let snapshot = store.load_prompt_snapshot();
        assert!(snapshot.soul.is_none());
        assert!(
            snapshot
                .memory_index
                .as_deref()
                .is_some_and(|s| s.contains("# Memory"))
        );
        assert!(snapshot.topic_files.is_empty());
        assert!(snapshot.journal_files.is_empty());

        std::fs::write(
            paths.soul_path(),
            format!(
                "  Soul persona {}  ",
                "\u{4e2d}".repeat(MAX_SOUL_PROMPT_BYTES)
            ),
        )
        .unwrap();
        let long_facts: String = (0..2000)
            .map(|index| format!("- 2026-01-01 fact {index} {}\n", "\u{4e2d}".repeat(10)))
            .collect();
        std::fs::write(paths.memory_index_path(), &long_facts).unwrap();
        std::fs::write(paths.memory_dir().join("b-topic.md"), "# B").unwrap();
        std::fs::write(paths.memory_dir().join("a-topic.md"), "# A").unwrap();
        std::fs::write(paths.memory_dir().join("ignore.txt"), "x").unwrap();
        std::fs::create_dir_all(paths.memory_dir().join("subdir")).unwrap();
        std::fs::write(paths.memory_journal_dir().join("2026-01.md"), "# Jan").unwrap();
        std::fs::write(paths.memory_journal_dir().join("2026-12.md"), "# Dec").unwrap();

        let snapshot = store.load_prompt_snapshot();
        let soul = snapshot.soul.expect("soul");
        assert!(soul.len() <= MAX_SOUL_PROMPT_BYTES);
        assert!(std::str::from_utf8(soul.as_bytes()).is_ok());
        let index = snapshot.memory_index.expect("index");
        assert!(index.len() <= MAX_MEMORY_PROMPT_BYTES);
        assert!(std::str::from_utf8(index.as_bytes()).is_ok());
        assert_eq!(snapshot.topic_files, vec!["a-topic.md", "b-topic.md"]);
        assert_eq!(snapshot.journal_files, vec!["2026-12.md", "2026-01.md"]);

        let section = store.format_prompt_section().expect("section");
        assert!(section.contains("<soul>"));
        assert!(section.contains("<memory>"));
        assert!(section.contains("MEMORY.md"));
        assert!(section.contains("memory/"));
        assert!(section.contains("- memory/a-topic.md"));
        assert!(section.contains("builtin__edit_file"));
        assert!(section.contains("YYYY-MM-DD"));
        cleanup(&paths);
    }

    #[test]
    fn prompt_section_notes_empty_memory_index() {
        let paths = temp_paths();
        let store = MemoryStore::new(paths.clone());
        std::fs::create_dir_all(&paths.home_dir).unwrap();
        std::fs::write(paths.memory_index_path(), "").unwrap();
        let section = store.format_prompt_section().expect("section");
        assert!(section.contains("MEMORY.md is currently empty."));
        cleanup(&paths);
    }
}
