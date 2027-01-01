//! Multi-root `SKILL.md` discovery and progressive-disclosure catalog.
//!
//! Skills follow the cross-agent convention used by Claude Code, Codex, and
//! Pi: each skill is a directory containing a `SKILL.md` file with YAML
//! frontmatter (`name`, `description`, and optional metadata). Discovery only
//! reads the head of each file; full instructions are loaded on demand when a
//! task matches.

use std::collections::HashSet;
use std::io::Read;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::contracts::AppPaths;

/// Maximum number of bytes read from each `SKILL.md` during discovery.
const SKILL_READ_LIMIT: u64 = 16 * 1024;
/// Target maximum number of characters for a single skill description in the
/// prompt catalog.
const MAX_PROMPT_DESCRIPTION_CHARS: usize = 220;
const SKILL_FILE_NAME: &str = "SKILL.md";

/// Origin of a discovered skill directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillSource {
    /// Metis-owned skills under `~/.metis/skills/`.
    MetisHome,
    /// Cross-agent shared skills under `~/.agents/skills/`.
    SharedAgents,
    /// Caller-supplied custom root.
    Custom(String),
}

/// A directory scanned for skill subdirectories.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillRoot {
    pub source: SkillSource,
    pub dir: PathBuf,
}

/// Parsed YAML frontmatter of a `SKILL.md` file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillFrontmatter {
    pub name: Option<String>,
    pub description: Option<String>,
    pub hidden: bool,
    pub version: Option<String>,
    pub allowed_tools: Option<String>,
}

/// Catalog entry describing a discovered skill.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillEntry {
    pub name: String,
    pub description: String,
    pub skill_dir: PathBuf,
    pub skill_file: PathBuf,
    pub source: SkillSource,
    pub hidden: bool,
    pub version: Option<String>,
    pub allowed_tools: Option<String>,
    pub has_references: bool,
    pub has_templates: bool,
    pub has_scripts: bool,
}

/// Result of scanning one or more skill roots.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillCatalog {
    pub skills: Vec<SkillEntry>,
    pub roots: Vec<SkillRoot>,
}

impl SkillCatalog {
    /// Discover skills from the given roots in priority order.
    ///
    /// Earlier roots override later roots when two skills share the same
    /// case-insensitive name. Missing roots and unreadable entries are
    /// ignored.
    pub fn discover(roots: &[SkillRoot]) -> Self {
        let mut skills: Vec<SkillEntry> = Vec::new();
        let mut seen_names: HashSet<String> = HashSet::new();

        for root in roots {
            let entries = match std::fs::read_dir(&root.dir) {
                Ok(entries) => entries,
                Err(_) => continue,
            };
            for entry in entries.flatten() {
                let file_name = entry.file_name();
                let file_name = file_name.to_string_lossy();
                if file_name.starts_with('.') {
                    continue;
                }
                let skill_dir = entry.path();
                // `metadata` follows symlinks and Windows directory junctions;
                // broken links return an error and are skipped below.
                let Ok(metadata) = std::fs::metadata(&skill_dir) else {
                    continue;
                };
                if !metadata.is_dir() {
                    continue;
                }
                let Some(skill_file) = find_skill_file(&skill_dir) else {
                    continue;
                };
                let Some(content) = read_skill_head(&skill_file) else {
                    continue;
                };
                let frontmatter = parse_skill_frontmatter(&content);
                let name = frontmatter
                    .name
                    .and_then(non_empty)
                    .unwrap_or_else(|| file_name.trim().to_string());
                if name.is_empty() {
                    continue;
                }
                let dedupe_key = name.to_lowercase();
                if !seen_names.insert(dedupe_key) {
                    continue;
                }
                let description = frontmatter
                    .description
                    .and_then(non_empty)
                    .unwrap_or_default();
                skills.push(SkillEntry {
                    name,
                    description,
                    skill_dir: skill_dir.clone(),
                    skill_file,
                    source: root.source.clone(),
                    hidden: frontmatter.hidden,
                    version: frontmatter.version.and_then(non_empty),
                    allowed_tools: frontmatter.allowed_tools.and_then(non_empty),
                    has_references: has_subdir(&skill_dir, "references"),
                    has_templates: has_subdir(&skill_dir, "templates"),
                    has_scripts: has_subdir(&skill_dir, "scripts"),
                });
            }
        }

        skills.sort_by(|left, right| {
            left.name
                .to_lowercase()
                .cmp(&right.name.to_lowercase())
                .then_with(|| left.name.cmp(&right.name))
        });

        Self {
            skills,
            roots: roots.to_vec(),
        }
    }

    /// Discover skills from Metis home plus an optional shared agents root.
    pub fn discover_for_paths(paths: &AppPaths, shared_skills_dir: Option<&Path>) -> Self {
        let mut roots = vec![SkillRoot {
            source: SkillSource::MetisHome,
            dir: paths.skills_dir(),
        }];
        if let Some(dir) = shared_skills_dir {
            roots.push(SkillRoot {
                source: SkillSource::SharedAgents,
                dir: dir.to_path_buf(),
            });
        }
        Self::discover(&roots)
    }

    /// Discover skills using the process environment for the shared root.
    pub fn discover_default(paths: &AppPaths) -> Self {
        let shared = AppPaths::resolve_shared_skills_dir();
        Self::discover_for_paths(paths, shared.as_deref())
    }

    /// All skills that are not marked `hidden`.
    pub fn visible_skills(&self) -> Vec<&SkillEntry> {
        self.skills.iter().filter(|skill| !skill.hidden).collect()
    }

    /// Return a cloned catalog excluding skills whose names appear in `disabled`
    /// (trimmed, case-insensitive). Preserves `roots` and remaining skill order.
    pub fn excluding_disabled(&self, disabled: &[String]) -> Self {
        let disabled_keys: HashSet<String> = disabled
            .iter()
            .map(|entry| entry.trim().to_lowercase())
            .filter(|entry| !entry.is_empty())
            .collect();
        let skills = self
            .skills
            .iter()
            .filter(|skill| !disabled_keys.contains(&skill.name.trim().to_lowercase()))
            .cloned()
            .collect();
        Self {
            skills,
            roots: self.roots.clone(),
        }
    }

    /// Look up a skill by name, case-insensitively. Hidden skills are
    /// included.
    pub fn find_by_name(&self, name: &str) -> Option<&SkillEntry> {
        let needle = name.trim();
        self.skills
            .iter()
            .find(|skill| skill.name.eq_ignore_ascii_case(needle))
    }

    /// Search visible skills by name or description.
    ///
    /// An empty query returns all visible skills. Name prefix matches rank
    /// first, then name substring matches, then description-only matches.
    pub fn search(&self, query: &str) -> Vec<&SkillEntry> {
        let visible = self.visible_skills();
        let needle = query.trim().to_lowercase();
        if needle.is_empty() {
            return visible;
        }

        let mut ranked: Vec<(u8, &SkillEntry)> = Vec::new();
        for skill in visible {
            let name = skill.name.to_lowercase();
            let description = skill.description.to_lowercase();
            let rank = if name.starts_with(&needle) {
                0
            } else if name.contains(&needle) {
                1
            } else if description.contains(&needle) {
                2
            } else {
                continue;
            };
            ranked.push((rank, skill));
        }
        ranked.sort_by(|(left_rank, left), (right_rank, right)| {
            left_rank
                .cmp(right_rank)
                .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
                .then_with(|| left.name.cmp(&right.name))
        });
        ranked.into_iter().map(|(_, skill)| skill).collect()
    }

    /// Format the compact `<available_skills>` prompt section.
    ///
    /// Returns `None` when there are no visible skills. Each description is
    /// shortened safely on a UTF-8 character boundary and the whole section
    /// respects `max_chars`.
    pub fn format_prompt_section(&self, max_chars: usize) -> Option<String> {
        let visible = self.visible_skills();
        if visible.is_empty() {
            return None;
        }

        let header = concat!(
            "<available_skills>\n",
            "Skills use progressive disclosure: when a task matches a skill, read its SKILL.md ",
            "via builtin__read_file before acting; do not read unrelated skills.\n",
            "Labels: metis = native skills in ~/.metis/skills; shared = external reference ",
            "skills in ~/.agents/skills, available only when relevant to the user's request. ",
            "Their presence does not mean Metis is running inside those external tools.\n"
        );
        let footer = "</available_skills>";

        let lines: Vec<String> = visible
            .iter()
            .map(|skill| {
                let description = concise_description(&skill.description);
                let source = source_label(&skill.source);
                if description.is_empty() {
                    format!(
                        "- {} ({}): [SKILL.md: {}]",
                        skill.name,
                        source,
                        skill.skill_file.display()
                    )
                } else {
                    format!(
                        "- {} ({}): {} [SKILL.md: {}]",
                        skill.name,
                        source,
                        description,
                        skill.skill_file.display()
                    )
                }
            })
            .collect();

        let fixed_chars = header.chars().count() + footer.chars().count();
        if fixed_chars >= max_chars {
            return Some(truncate_chars(&format!("{header}{footer}"), max_chars));
        }

        let mut out = String::from(header);
        let mut used = fixed_chars;
        for line in &lines {
            let line_chars = line.chars().count() + 1;
            if used + line_chars > max_chars {
                break;
            }
            out.push_str(line);
            out.push('\n');
            used += line_chars;
        }
        out.push_str(footer);
        if out.chars().count() > max_chars {
            out = truncate_chars(&out, max_chars);
        }
        Some(out)
    }
}

fn source_label(source: &SkillSource) -> &str {
    match source {
        SkillSource::MetisHome => "metis",
        SkillSource::SharedAgents => "shared",
        SkillSource::Custom(label) => label.as_str(),
    }
}

fn non_empty(value: String) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn has_subdir(skill_dir: &Path, name: &str) -> bool {
    std::fs::metadata(skill_dir.join(name))
        .map(|metadata| metadata.is_dir())
        .unwrap_or(false)
}

fn find_skill_file(skill_dir: &Path) -> Option<PathBuf> {
    let canonical = skill_dir.join(SKILL_FILE_NAME);
    if canonical.is_file() {
        return Some(canonical);
    }
    let lowercase = skill_dir.join("skill.md");
    if lowercase.is_file() {
        return Some(lowercase);
    }
    let entries = std::fs::read_dir(skill_dir).ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name
            .to_str()
            .is_some_and(|name| name.eq_ignore_ascii_case(SKILL_FILE_NAME))
        {
            let path = entry.path();
            if path.is_file() {
                return Some(path);
            }
        }
    }
    None
}

fn read_skill_head(path: &Path) -> Option<String> {
    let file = std::fs::File::open(path).ok()?;
    let mut buffer = Vec::with_capacity(SKILL_READ_LIMIT as usize);
    file.take(SKILL_READ_LIMIT).read_to_end(&mut buffer).ok()?;
    Some(String::from_utf8_lossy(&buffer).into_owned())
}

/// Parse the YAML frontmatter of a `SKILL.md` document.
///
/// Handles single-line scalars (plain, single-quoted, double-quoted), block
/// scalars (`|`, `|-`, `|+`, `>`, `>-`, `>+`), a nested `metadata:` block with
/// `version`, `hidden`, and `allowed-tools`. When frontmatter is missing or
/// the description is empty, the first non-empty non-heading line of the
/// Markdown body is used as the description.
pub fn parse_skill_frontmatter(content: &str) -> SkillFrontmatter {
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);
    let normalized = content.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();

    let mut frontmatter = SkillFrontmatter::default();
    let body_start = if lines.first().is_some_and(|line| line.trim() == "---") {
        match lines
            .iter()
            .enumerate()
            .skip(1)
            .find(|(_, line)| matches!(line.trim_end(), "---" | "..."))
            .map(|(index, _)| index)
        {
            Some(close_index) => {
                parse_frontmatter_block(&lines[1..close_index], &mut frontmatter);
                close_index + 1
            }
            None => 1,
        }
    } else {
        0
    };

    if frontmatter
        .description
        .as_deref()
        .is_none_or(|description| description.trim().is_empty())
    {
        let body = if body_start < lines.len() {
            lines[body_start..].join("\n")
        } else {
            String::new()
        };
        frontmatter.description = fallback_description(&body);
    }

    frontmatter.name = frontmatter.name.and_then(non_empty);
    frontmatter.description = frontmatter.description.and_then(non_empty);
    frontmatter.version = frontmatter.version.and_then(non_empty);
    frontmatter.allowed_tools = frontmatter.allowed_tools.and_then(non_empty);
    frontmatter
}

fn parse_frontmatter_block(lines: &[&str], frontmatter: &mut SkillFrontmatter) {
    let mut index = 0;
    let mut in_metadata = false;

    while index < lines.len() {
        let raw = lines[index];
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            index += 1;
            continue;
        }
        let indent = leading_indent(raw);

        if indent == 0 {
            let Some(colon) = raw.find(':') else {
                index += 1;
                continue;
            };
            let key = raw[..colon].trim().to_ascii_lowercase();
            let value_raw = raw[colon + 1..].trim();

            if let Some(indicator) = block_scalar_indicator(value_raw) {
                let (text, next_index) = collect_block_scalar(lines, index + 1, indent, indicator);
                assign_frontmatter_value(frontmatter, &key, Some(text));
                in_metadata = false;
                index = next_index;
                continue;
            }

            if value_raw.is_empty() {
                in_metadata = key == "metadata";
                index += 1;
                continue;
            }

            assign_frontmatter_value(frontmatter, &key, parse_yaml_scalar(value_raw));
            in_metadata = false;
            index += 1;
            continue;
        }

        if in_metadata && let Some(colon) = raw.find(':') {
            let key = raw[..colon].trim().to_ascii_lowercase();
            let value_raw = raw[colon + 1..].trim();
            if key == "version" {
                if let Some(indicator) = block_scalar_indicator(value_raw) {
                    let (text, next_index) =
                        collect_block_scalar(lines, index + 1, indent, indicator);
                    assign_frontmatter_value(frontmatter, "version", Some(text));
                    index = next_index;
                    continue;
                }
                assign_frontmatter_value(frontmatter, "version", parse_yaml_scalar(value_raw));
            }
        }
        index += 1;
    }
}

fn leading_indent(line: &str) -> usize {
    line.chars()
        .take_while(|character| *character == ' ' || *character == '\t')
        .count()
}

fn block_scalar_indicator(value: &str) -> Option<&str> {
    let token = value.split_whitespace().next()?;
    match token {
        "|" | "|-" | "|+" | ">" | ">-" | ">+" => Some(token),
        _ => None,
    }
}

fn collect_block_scalar(
    lines: &[&str],
    start: usize,
    parent_indent: usize,
    indicator: &str,
) -> (String, usize) {
    let mut end = start;
    while end < lines.len() {
        let line = lines[end];
        if line.trim().is_empty() {
            end += 1;
            continue;
        }
        if leading_indent(line) <= parent_indent {
            break;
        }
        end += 1;
    }

    // Drop trailing blank lines from the raw slice; chomping is applied
    // below, and callers trim stored values anyway.
    let mut trimmed_end = end;
    while trimmed_end > start && lines[trimmed_end - 1].trim().is_empty() {
        trimmed_end -= 1;
    }

    let block_indent = lines[start..trimmed_end]
        .iter()
        .filter(|line| !line.trim().is_empty())
        .map(|line| leading_indent(line))
        .min()
        .unwrap_or(parent_indent + 1);

    let dedented: Vec<String> = lines[start..trimmed_end]
        .iter()
        .map(|line| {
            if line.trim().is_empty() {
                String::new()
            } else {
                strip_indent(line, block_indent)
            }
        })
        .collect();

    let folded = indicator.starts_with('>');
    let mut text = if folded {
        let mut out = String::new();
        for (position, line) in dedented.iter().enumerate() {
            if position > 0 {
                if line.is_empty() || dedented[position - 1].is_empty() {
                    out.push('\n');
                } else {
                    out.push(' ');
                }
            }
            out.push_str(line);
        }
        out
    } else {
        dedented.join("\n")
    };

    if indicator.ends_with('-') {
        text = text.trim_end_matches('\n').to_string();
    } else if !indicator.ends_with('+') {
        text = text.trim_end().to_string();
    }

    (text, end)
}

fn strip_indent(line: &str, indent: usize) -> String {
    let mut chars = line.chars();
    let mut consumed = 0;
    let mut result = String::new();
    while consumed < indent {
        match chars.next() {
            Some(character @ (' ' | '\t')) => {
                let _ = character;
                consumed += 1;
            }
            Some(other) => {
                result.push(other);
                break;
            }
            None => break,
        }
    }
    result.extend(chars);
    result
}

fn assign_frontmatter_value(frontmatter: &mut SkillFrontmatter, key: &str, value: Option<String>) {
    match key {
        "name" => frontmatter.name = value.and_then(non_empty),
        "description" => frontmatter.description = value.and_then(non_empty),
        "hidden" => {
            if let Some(value) = value {
                frontmatter.hidden = matches!(
                    value.trim().to_ascii_lowercase().as_str(),
                    "true" | "yes" | "on" | "1"
                );
            }
        }
        "version" => frontmatter.version = value.and_then(non_empty),
        "allowed-tools" | "allowed_tools" | "allowedtools" => {
            frontmatter.allowed_tools = value.and_then(non_empty);
        }
        _ => {}
    }
}

fn parse_yaml_scalar(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Some(rest) = trimmed.strip_prefix('"') {
        let mut out = String::new();
        let mut chars = rest.chars();
        while let Some(character) = chars.next() {
            match character {
                '\\' => match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some('r') => out.push('\r'),
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some('/') => out.push('/'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => out.push('\\'),
                },
                '"' => break,
                other => out.push(other),
            }
        }
        return Some(out);
    }

    if let Some(rest) = trimmed.strip_prefix('\'') {
        let mut out = String::new();
        let mut chars = rest.chars().peekable();
        while let Some(character) = chars.next() {
            if character == '\'' {
                if chars.peek() == Some(&'\'') {
                    chars.next();
                    out.push('\'');
                } else {
                    break;
                }
            } else {
                out.push(character);
            }
        }
        return Some(out);
    }

    if matches!(trimmed, "~" | "null" | "Null" | "NULL") {
        return None;
    }
    Some(trimmed.to_string())
}

fn fallback_description(body: &str) -> Option<String> {
    for line in body.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        return Some(trimmed.to_string());
    }
    None
}

fn concise_description(description: &str) -> String {
    let collapsed = description.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_chars(&collapsed, MAX_PROMPT_DESCRIPTION_CHARS)
}

fn truncate_chars(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        return value.to_string();
    }
    if max_chars < 3 {
        return value.chars().take(max_chars).collect();
    }
    let mut truncated: String = value.chars().take(max_chars - 3).collect();
    truncated.push_str("...");
    truncated
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root() -> PathBuf {
        std::env::temp_dir().join(format!("metis-skills-{}", uuid::Uuid::new_v4()))
    }

    fn write_skill(root: &Path, dir_name: &str, file_name: &str, content: &str) -> PathBuf {
        let dir = root.join(dir_name);
        std::fs::create_dir_all(&dir).expect("create skill dir");
        std::fs::write(dir.join(file_name), content).expect("write skill file");
        dir
    }

    #[test]
    fn parses_basic_and_quoted_frontmatter() {
        let content = "\u{feff}---\r\nname: \"quoted \\\"name\\\"\"\r\ndescription: 'it''s fine'\r\nhidden: true\r\nallowed-tools: \"Bash, Read\"\r\nmetadata:\r\n  version: \"1.2.3\"\r\n---\r\n# Title\r\nBody\r\n";
        let frontmatter = parse_skill_frontmatter(content);
        assert_eq!(frontmatter.name.as_deref(), Some("quoted \"name\""));
        assert_eq!(frontmatter.description.as_deref(), Some("it's fine"));
        assert!(frontmatter.hidden);
        assert_eq!(frontmatter.allowed_tools.as_deref(), Some("Bash, Read"));
        assert_eq!(frontmatter.version.as_deref(), Some("1.2.3"));
    }

    #[test]
    fn parses_block_scalar_descriptions() {
        let literal = "---\nname: literal\ndescription: |-\n  First line\n  Second line\n---\n";
        let frontmatter = parse_skill_frontmatter(literal);
        assert_eq!(
            frontmatter.description.as_deref(),
            Some("First line\nSecond line")
        );

        let folded = "---\nname: folded\ndescription: >-\n  First line\n  Second line\n---\n";
        let frontmatter = parse_skill_frontmatter(folded);
        assert_eq!(
            frontmatter.description.as_deref(),
            Some("First line Second line")
        );

        let clip = "---\nname: clip\ndescription: |\n  Line one\n  Line two\n---\n";
        let frontmatter = parse_skill_frontmatter(clip);
        assert_eq!(
            frontmatter.description.as_deref(),
            Some("Line one\nLine two")
        );
    }

    #[test]
    fn falls_back_to_first_body_line() {
        let no_frontmatter = "# Skill Title\n\n  Does useful things.\n\nMore text.";
        let frontmatter = parse_skill_frontmatter(no_frontmatter);
        assert_eq!(
            frontmatter.description.as_deref(),
            Some("Does useful things.")
        );

        let empty_description =
            "---\nname: demo\ndescription: \"\"\n---\n# Heading\n\nBody first line\n";
        let frontmatter = parse_skill_frontmatter(empty_description);
        assert_eq!(frontmatter.name.as_deref(), Some("demo"));
        assert_eq!(frontmatter.description.as_deref(), Some("Body first line"));
    }

    #[test]
    fn discovers_multi_root_with_override_and_metadata() {
        let base = temp_root();
        let metis_root = base.join("metis");
        let shared_root = base.join("shared");
        std::fs::create_dir_all(&metis_root).unwrap();
        std::fs::create_dir_all(&shared_root).unwrap();

        let alpha_dir = write_skill(
            &metis_root,
            "alpha",
            "SKILL.md",
            "---\nname: alpha\ndescription: Metis alpha\n---\n",
        );
        std::fs::create_dir_all(alpha_dir.join("references")).unwrap();
        std::fs::create_dir_all(alpha_dir.join("templates")).unwrap();
        write_skill(
            &shared_root,
            "alpha-shared",
            "SKILL.md",
            "---\nname: Alpha\ndescription: Shared alpha should lose\n---\n",
        );
        write_skill(
            &shared_root,
            "beta",
            "skill.md",
            "---\nname: Beta\ndescription: From shared\nhidden: true\n---\n",
        );
        write_skill(
            &shared_root,
            "gamma",
            "Skill.md",
            "# Gamma\n\nGamma fallback description\n",
        );
        let zeta_dir = write_skill(
            &metis_root,
            "scripts-only",
            "SKILL.md",
            "---\nname: zeta\ndescription: Has scripts\n---\n",
        );
        std::fs::create_dir_all(zeta_dir.join("scripts")).unwrap();
        std::fs::create_dir_all(metis_root.join(".hidden-skill")).unwrap();
        std::fs::write(
            metis_root.join(".hidden-skill/SKILL.md"),
            "---\nname: hidden-dir\ndescription: nope\n---\n",
        )
        .unwrap();
        std::fs::write(metis_root.join(".skills_store_lock.json"), "{}").unwrap();

        let roots = vec![
            SkillRoot {
                source: SkillSource::MetisHome,
                dir: metis_root.clone(),
            },
            SkillRoot {
                source: SkillSource::SharedAgents,
                dir: shared_root.clone(),
            },
            SkillRoot {
                source: SkillSource::Custom("missing".to_string()),
                dir: base.join("does-not-exist"),
            },
        ];
        let catalog = SkillCatalog::discover(&roots);

        let names: Vec<&str> = catalog.skills.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["alpha", "Beta", "gamma", "zeta"]);
        let alpha = catalog.find_by_name("ALPHA").unwrap();
        assert_eq!(alpha.description, "Metis alpha");
        assert_eq!(alpha.source, SkillSource::MetisHome);
        assert!(alpha.has_references);
        assert!(alpha.has_templates);
        assert!(!alpha.has_scripts);
        let zeta = catalog.find_by_name("zeta").unwrap();
        assert!(zeta.has_scripts);
        let beta = catalog.find_by_name("beta").unwrap();
        assert!(beta.hidden);
        assert_eq!(beta.source, SkillSource::SharedAgents);
        let gamma = catalog.find_by_name("gamma").unwrap();
        assert_eq!(gamma.description, "Gamma fallback description");

        let visible: Vec<&str> = catalog
            .visible_skills()
            .iter()
            .map(|s| s.name.as_str())
            .collect();
        assert_eq!(visible, vec!["alpha", "gamma", "zeta"]);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn discovers_scripts_flag_and_missing_roots_gracefully() {
        let base = temp_root();
        let root = base.join("skills");
        let zeta_dir = write_skill(
            &root,
            "zeta",
            "SKILL.md",
            "---\nname: zeta\ndescription: scripted\n---\n",
        );
        std::fs::create_dir_all(zeta_dir.join("scripts")).unwrap();
        let catalog = SkillCatalog::discover_for_paths(&AppPaths::from_home(&base), Some(&root));
        let zeta = catalog.find_by_name("zeta").unwrap();
        assert!(zeta.has_scripts);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn skips_broken_symlinks_and_follows_valid_ones() {
        use std::os::unix::fs::symlink;

        let base = temp_root();
        let root = base.join("skills");
        std::fs::create_dir_all(&root).unwrap();
        let real = write_skill(
            &base,
            "real-skill",
            "SKILL.md",
            "---\nname: linked\ndescription: Via symlink\n---\n",
        );
        symlink(&real, root.join("linked")).unwrap();
        symlink(base.join("missing-target"), root.join("broken")).unwrap();
        let catalog = SkillCatalog::discover(&[SkillRoot {
            source: SkillSource::MetisHome,
            dir: root,
        }]);
        assert_eq!(catalog.skills.len(), 1);
        assert_eq!(catalog.skills[0].name, "linked");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn search_ranks_name_matches_before_description_matches() {
        let base = temp_root();
        let root = base.join("skills");
        write_skill(
            &root,
            "one",
            "SKILL.md",
            "---\nname: pdf-tools\ndescription: work with documents\n---\n",
        );
        write_skill(
            &root,
            "two",
            "SKILL.md",
            "---\nname: writer\ndescription: exports pdf easily\n---\n",
        );
        write_skill(
            &root,
            "three",
            "SKILL.md",
            "---\nname: PDF\ndescription: converter\n---\n",
        );
        write_skill(
            &root,
            "four",
            "SKILL.md",
            "---\nname: hidden-pdf\ndescription: pdf hidden\nhidden: true\n---\n",
        );

        let catalog = SkillCatalog::discover(&[SkillRoot {
            source: SkillSource::MetisHome,
            dir: root,
        }]);
        let results: Vec<&str> = catalog
            .search("pdf")
            .iter()
            .map(|s| s.name.as_str())
            .collect();
        assert_eq!(results, vec!["PDF", "pdf-tools", "writer"]);
        assert_eq!(catalog.search("   ").len(), 3);
        assert!(catalog.search("no-match").is_empty());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn format_prompt_section_respects_budget_and_visibility() {
        let base = temp_root();
        let root = base.join("skills");
        let long_description = "\u{4e2d}\u{6587}".repeat(200);
        write_skill(
            &root,
            "one",
            "SKILL.md",
            &format!("---\nname: alpha\ndescription: {}\n---\n", long_description),
        );
        write_skill(
            &root,
            "two",
            "SKILL.md",
            "---\nname: beta\ndescription: short\n---\n",
        );
        write_skill(
            &root,
            "three",
            "SKILL.md",
            "---\nname: secret\ndescription: hidden\nhidden: true\n---\n",
        );

        let catalog = SkillCatalog::discover(&[SkillRoot {
            source: SkillSource::MetisHome,
            dir: root,
        }]);
        let section = catalog.format_prompt_section(4000).expect("section");
        assert!(section.starts_with("<available_skills>"));
        assert!(section.ends_with("</available_skills>"));
        assert!(section.contains("builtin__read_file"));
        assert!(section.contains("- alpha (metis):"));
        assert!(section.contains("- beta (metis): short"));
        assert!(section.contains("SKILL.md:"));
        assert!(!section.contains("secret"));

        let full = catalog.format_prompt_section(10_000).unwrap();
        assert!(full.contains("SKILL.md: "));
        assert!(full.chars().count() <= 10_000);

        let tight = catalog.format_prompt_section(200).unwrap();
        assert!(tight.chars().count() <= 200);

        let empty_catalog = SkillCatalog::discover(&[SkillRoot {
            source: SkillSource::MetisHome,
            dir: base.join("missing"),
        }]);
        assert!(empty_catalog.format_prompt_section(1000).is_none());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn excluding_disabled_filters_case_insensitively_and_updates_prompt() {
        let base = temp_root();
        let root = base.join("skills");
        write_skill(
            &root,
            "one",
            "SKILL.md",
            "---\nname: Alpha\ndescription: keep or disable\n---\n",
        );
        write_skill(
            &root,
            "two",
            "SKILL.md",
            "---\nname: beta\ndescription: second skill\n---\n",
        );

        let catalog = SkillCatalog::discover(&[SkillRoot {
            source: SkillSource::MetisHome,
            dir: root,
        }]);
        let unchanged = catalog.excluding_disabled(&[]);
        assert_eq!(unchanged, catalog);
        assert_eq!(unchanged.roots, catalog.roots);

        let disabled = vec!["  aLpHa ".to_string(), "   ".to_string()];
        let filtered = catalog.excluding_disabled(&disabled);
        assert_eq!(filtered.roots, catalog.roots);
        assert_eq!(
            filtered
                .skills
                .iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>(),
            vec!["beta"]
        );

        let section = filtered.format_prompt_section(6000).unwrap();
        assert!(section.contains("- beta (metis):"));
        assert!(!section.contains("- Alpha (metis):"));

        let all_disabled = catalog.excluding_disabled(&["alpha".into(), "BETA".into()]);
        assert!(all_disabled.format_prompt_section(6000).is_none());
        let _ = std::fs::remove_dir_all(&base);
    }
}
