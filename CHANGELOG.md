# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0/).

## [Unreleased]

## [0.2.0] - 2027-01-02

### Added
- Choose a workspace per session, relocate unavailable folders, reference workspace files with `@`, and attach external file snapshots.
- Paste images into the composer, preview them before sending, and edit and resend earlier user messages.
- Manage multiple providers and switch models from the composer or with `/model`. New profiles include optional Magpie and OpenCode Go presets. The latter includes DeepSeek V4.1 Flash and requires a key.
- Manage multiple HTTP and local stdio MCP servers, import JSON, review commands before trusting them, and select tools from a discovered catalog.
- Browse memory and skills in Settings, inspect skill details, and disable individual skills without deleting their files.

### Changed
- Settings now fills the main window. The Models tab separates the active model picker from provider configuration and connection testing.
- Provider setup supports editable presets, custom endpoints, manual model IDs, and a searchable multi-select model list. Unsaved changes prompt on return.
- Updated the welcome screen, title bar, composer, and About panel. Added a bilingual website.
- Batched streaming writes and moved desktop I/O off the UI thread.
- Agents can read protected configuration files. Writes to these files and access to private runtime data remain blocked.

### Fixed
- Testing or listing models for a new or changed endpoint no longer reuses a saved key from another endpoint.
- Fixed a UTF-8 boundary panic in model command detection and suppressed console windows for Windows release builds and child processes.

### Upgrade
- Back up the profile and runtime directory with Metis closed. The SQLite schema upgrades from 1 to 4 on first launch. Restore the pre-upgrade backup before returning to v0.1.0.

## [0.1.0] - 2026-12-31

### Added
- Native Rust workspace (`metis-core`, `metis-agent`, `metis-desktop`) built on GPUI `0.2.2` and `yoagent 0.28.4`.
- Frozen 4-primitive built-in toolset (`builtin__read_file`, `builtin__write_file`, `builtin__edit_file`, `builtin__shell`) with `Restricted` / `FullAccess` access modes, approval confirmation bar, and approval-wait timeout exclusion.
- Hard safety invariants: `StopReason::ToolUse` enforcement with `finish_reason=length` synchronous `abort()`, Windows Credential Manager secret storage, protected config/data path redlines, child process environment sanitization, and Windows Job Object / Unix process group cleanup.
- File-first two-layer memory (`SOUL.md`, `MEMORY.md`, `memory/<topic>.md`, `memory/journal/YYYY-MM.md`) with secret detection, anti-bulk-wipe guard, and undoable audit history (`memory-history.json`).
- Progressive-disclosure Agent Skills discovery (`~/.metis/skills` priority over `~/.agents/skills`), built-in Metis starter skills (`find-skills`, `create-skill`), restrained top-level `/` menu, and inline `/skills` public skill search.
- HTTP/SSE and stdio MCP client integration with tool allowlists, credential isolation, and degraded-state reporting.
- Metis G5 Obsidian (dark) and Ceramic (light) dual-theme shell, unified `UiIcon` vector icon system, full GFM Markdown rendering (`pulldown-cmark`) with CJK kinsoku line-breaking, message action bars (in-place regenerate, copy, scroll-to-top, sources capsule, hover timestamps), independent translation card, and SQLite FTS5 session persistence.
- Open-source governance: MIT `LICENSE`, `AGENTS.md`, `CONTRIBUTING.md`, `CHANGELOG.md`, and refreshed project documentation.
