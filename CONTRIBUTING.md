# Contributing to Metis

感谢关注并参与 Metis 的建设。在提交代码前，请先阅读本指南（AI Agent 同时遵守 [AGENTS.md](AGENTS.md)）。

## 1. 分支策略

- `master` 为稳定发布分支，`develop` 为日常开发集成分支；严禁直接在 `main` / `master` 分支开发或提交。
- 新任务必须基于最新 `develop` 切出独立分支，完成后经审核合并回 `develop`：
  - 新功能：`feat/<short-desc>`（例如 `feat/skill-sync`）
  - 缺陷修复：`fix/<short-desc>`（例如 `fix/taskbar-icon`）
  - 工程、文档与杂项：`chore/<short-desc>`（例如 `chore/release-0.1.0`）
- 保持单次 PR / 分支聚焦单一目标，避免顺手重构或格式化与当前任务无关的文件，保持 Diff 最小化。

## 2. 提交规范（Conventional Commits）

所有 Commit 遵循：

```text
<type>(<scope>): <subject>
```

- `type`：`feat` | `fix` | `refactor` | `docs` | `test` | `chore`
- `scope`（推荐）：`core`、`agent`、`desktop`、`ui`、`docs`、`repo` 等
- 保持原子化提交：单次 Commit 只做一件事；提交信息不使用 emoji。

示例：
- `feat(core): add file-first memory store and audit history`
- `fix(desktop): restore taskbar icon when window is visible`
- `docs(workflow): add contributing guide and changelog`

### 禁止事项

- 严禁在未经明确授权的情况下执行 `git push --force`、`git reset --hard` 或使用 `--no-verify` 跳过 hooks。
- 严禁提交 `.env`、API Key、凭据文件、本机隐私路径、大体积构建产物或本地运行缓存。

## 3. 提交前自检

在提交代码或发起 PR 前，请在仓库根目录执行并确认全部通过（Windows PowerShell 5.1）：

```powershell
cargo fmt --all -- --check
cargo check --workspace --all-targets --locked
cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
```

涉及 `apps/metis-desktop` 改动时，补充构建 Release 并检查 Obsidian / Ceramic 双主题渲染效果：

```powershell
cargo build --release -p metis-desktop --locked
```

## 4. 版本机制与发布流程（SemVer）

Metis 遵循 [Semantic Versioning 2.0.0](https://semver.org/)，唯一版本源位于根目录 [Cargo.toml](Cargo.toml) 的 `[workspace.package].version`（三个 crate 统一继承 `version.workspace = true`）。

- **`0.x.y` 阶段**：
  - `MINOR`（`0.2.0`、`0.3.0`）：阶段性功能里程碑或架构级增强。
  - `PATCH`（`0.1.1`、`0.1.2`）：向后兼容的缺陷修复、UI 细节打磨与文档修订。
- **`1.0.0` 及以后**：严格按 `MAJOR`（破坏性配置/契约变更）、`MINOR`（向后兼容新功能）、`PATCH`（缺陷修复）递增。

### 发版步骤

1. 从最新 `develop` 切出发布分支 `chore/release-vX.Y.Z`。
2. 更新根 [Cargo.toml](Cargo.toml) 的版本号，运行 `cargo check --workspace --locked` 同步 `Cargo.lock`。
3. 在 [CHANGELOG.md](CHANGELOG.md) 中将 `[Unreleased]` 整理归档至 `[X.Y.Z] - YYYY-MM-DD`。
4. 跑完第 3 节全量验证门禁与 Release 构建，提交 `chore(release): prepare vX.Y.Z` 并经审核先合入 `develop`，再合入 `master`。
5. 在 `master` 对应提交上打 annotated tag：`git tag -a vX.Y.Z -m "Release vX.Y.Z"`，经人工确认后再推送分支与 tag 并发布 Release 产物。
