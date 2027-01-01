# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0/).

## [Unreleased]

### Changed
- Settings now fills the main window. The Models tab separates the active model picker from provider configuration and connection testing.
- Provider setup includes four editable presets, custom endpoints, manual model IDs, and a searchable multi-select model list. Unsaved changes prompt on return.

### Fixed
- Testing or listing models for a new or changed endpoint no longer reuses a saved key from another endpoint.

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
