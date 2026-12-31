# AGENTS.md

Metis 是一款极简原生桌面端 Agent（Rust + GPUI + yoagent）：内置工具冻结为 4 个通用原语（`read_file`、`write_file`、`edit_file`、`shell`），知识与流程扩展走标准 `SKILL.md`（原生兼容 `~/.agents/skills` 与 `~/.metis/skills`），外部能力走 MCP。

## 架构与依赖红线

- `metis-core` 不依赖 `gpui` 或 `yoagent`；跨 crate 共享契约统一维护在 `crates/metis-core/src/contracts.rs` 并保持向后兼容。
- `metis-agent` 独占模型调用、工具执行、安全门禁与 MCP 生命周期，不依赖 `gpui`。
- `apps/metis-desktop` 的 GPUI 主线程不做阻塞磁盘或网络 I/O；后台状态与运行统一经 `RuntimeBridge` / `Backend` 在 Tokio 运行时执行。
- 优先复用现有 workspace 依赖；确需新增 crate 时说明理由并同步更新 `Cargo.lock`。

## 容易踩坑的代码库约定（Gotchas）

- **停止原因门禁**：工具派发前须按助手快照校验 `StopReason::ToolUse`；遇到 `finish_reason=length` 必须拒绝工具并同步 `abort()` 终止循环，防止截断后继续重试。
- **保护边界与隔离**：`~/.metis/config.toml`（及未放行根目录配置文件）在 `Restricted` 和 `FullAccess` 模式下均**可读不可写**（`read_file` 与纯只读 `shell` 放行，写/改/非只读 `shell` 硬拒绝），`%LOCALAPPDATA%\metis\`（`metis.db`、`memory-history.json` 等运行态数据）读写均硬拒绝（含符号链接防逃逸）；凭据仅存 Windows Credential Manager；子进程须清洗敏感环境变量及外部宿主变量（`ORCA_*`/`CLAUDE*`/`CODEX_*` 等）并绑定 Job Object / 进程组；记忆写入须保留脱敏、防误删与可撤销审计机制。
- **G5 双主题与图标**：所有颜色必须从 `apps/metis-desktop/src/ui/theme.rs` 的 `ThemePalette` 读取，兼顾 Obsidian（深色）与 Ceramic（浅色）；UI 图标统一走 `apps/metis-desktop/src/ui/icons.rs`（`UiIcon` + GPUI `PathBuilder`）；新增内嵌资源须同步登记 `apps/metis-desktop/build.rs`。
- **CJK 排版与选区**：文本折行必须走 `apps/metis-desktop/src/ui/text_layout.rs`（含 CJK 避头尾），不得回退到 GPUI 默认 `LineWrapper`，并保持 Markdown 纯文本块与选区索引 1:1 对齐。
- **Windows 任务栏图标**：窗口显示时保持 `WS_EX_APPWINDOW & !WS_EX_TOOLWINDOW` 并在显示前绑定双尺寸图标（`apply_window_icon`），避免窗口可见时任务栏图标消失；`Esc` 遵循 IME -> 命令菜单 -> 临时卡片 -> 隐藏窗口顺序。
- **Shell 语法**：Windows 开发环境默认为 PowerShell 5.1，使用 `;` 串联并检查 `$LASTEXITCODE`，不要使用 `&&`。

## Git 与版本规范

- **分支策略**：`master` 为稳定发布分支，`develop` 为日常开发集成分支；严禁直接在 `main` / `master` 开发或提交。新任务必须基于最新 `develop` 切出独立分支（`feat/<desc>`、`fix/<desc>`、`chore/<desc>`），完成后合回 `develop`；仅发版时经确认从 `develop` 合入 `master` 并打 tag。
- **提交规范**：遵循 Conventional Commits（`feat|fix|refactor|docs|test|chore(scope): subject`），保持原子化提交，单次 Commit 只做一件事。
- **最小化 Diff**：严禁顺手重构或格式化与当前任务无关的文件；`git commit` 前须确保下方全部验证门禁通过。
- **版本机制**：遵循 SemVer，以根 `Cargo.toml` 的 `[workspace.package].version` 为唯一版本源；`0.x.y` 阶段次版本号（`MINOR`）对应功能里程碑、修订号（`PATCH`）对应缺陷修复；发布时同步更新 `CHANGELOG.md` 并打 `vX.Y.Z` tag。
- **严禁操作（除非人类明确授权）**：
  - `git push --force` / `git reset --hard`
  - 使用 `--no-verify` 跳过 hooks
  - 自动执行 `git push` 或合并 PR / 合并主分支
  - 提交 `.env`、密钥、大体积二进制文件或本地缓存

## 交付验证与视觉闭环

```powershell
cargo fmt --all -- --check
cargo check --workspace --all-targets --locked
cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo build --release -p metis-desktop --locked   # 涉及桌面端改动时执行
```

- 涉及桌面端 UI、布局、主题或排版改动时，使用 `METIS_THEME=obsidian` 与 `METIS_THEME=ceramic` 实际截屏并打开 PNG 目检，确认无裁切、溢出与对比度问题，不靠文字推测。
- 汇报结果时如实区分「已自动验证」与「未实机验证（如中文 IME、托盘、热键冲突、多屏 DPI）」；产品或架构边界变化时同步更新对应文档。

## 按需查阅

- 产品哲学、交互与 Non-Goals：[docs/product.md](docs/product.md)
- 分层架构、安全矩阵与 ADR：[docs/architecture.md](docs/architecture.md)
- 演进路线与验收清单：[docs/implementation-plan.md](docs/implementation-plan.md) · [docs/validation.md](docs/validation.md)
- 贡献与发版指南：[CONTRIBUTING.md](CONTRIBUTING.md) · [CHANGELOG.md](CHANGELOG.md) · [README.md](README.md)
