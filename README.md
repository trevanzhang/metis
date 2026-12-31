# Metis

**Metis（墨提斯 / Μῆτις）** —— 寓意实践智慧与灵活应变。一款践行极简主义的原生桌面端 Agent 工具，使用 Rust + GPUI + yoagent 构建。

按下全局热键（默认 `Alt + Shift + X`）即可随时呼出，延续当前对话，完成问答、翻译、本机文件与命令协作，或结合记忆、技能与 MCP 完成复杂多步任务。

## 核心理念

- **薄 Harness、强模型**：随着 AI 模型持续变强，宿主不需要复杂的意图路由、固定工作流模板或几十个窄口径专有工具。给模型 4 个通用原语，把「机巧权变」交还给模型本身。
- **4 原语内核 + 双轨扩展**：
  - 内置工具固定为 4 个通用原语：`read_file`、`write_file`、`edit_file`、`shell`。
  - **知识与流程扩展（Skills）**：基于标准 `SKILL.md` 渐进披露，原生兼容 `~/.agents/skills` 公共技能目录与 `~/.metis/skills` 专属目录。
  - **外部服务扩展（MCP）**：支持 HTTP/SSE 与 stdio MCP 服务，具备工具白名单、凭据隔离与子进程生命周期清理。
- **文件优先的长期记忆**：`SOUL.md`、`MEMORY.md`、`memory/<topic>.md` 与 `memory/journal/YYYY-MM.md` 全部以人类可直接阅读编辑的纯 Markdown 存储，配合宿主侧防泄密、防误删护栏与行级撤销历史。
- **原生轻量桌面体验**：G5 **Obsidian（石墨黑曜石）** / **Ceramic（银白陶瓷）** 双主题与矢量图标体系，完整 GFM Markdown 渲染与 CJK 避头尾排版，零 Electron / Node / Python 宿主依赖。

## 目录结构

### 本地数据与用户资产

```text
~/.metis/                    # 用户可读写的 Metis 主目录（METIS_HOME 可覆盖）
├── config.toml              # 模型、MCP、热键与访问模式配置（受保护）
├── SOUL.md                  # 个人偏好与工作约定（可选）
├── MEMORY.md                # 核心长期记忆热索引（一行一事实，按日期倒序）
├── memory/                  # 专题记忆（<topic>.md）与月度日志（journal/YYYY-MM.md）
├── skills/                  # Metis 专属技能（同名覆盖 ~/.agents/skills）
└── workspace/               # Agent 默认工作目录与沙箱读写区

~/.agents/skills/            # 跨 Agent 公共技能目录（自动扫描，METIS_SHARED_SKILLS_DIR 可覆盖）

%LOCALAPPDATA%\metis\        # 运行态数据（受保护，METIS_DATA_DIR 可覆盖）
├── metis.db                 # SQLite 会话、消息、工具回执与 FTS5 检索索引
├── memory-history.json      # MEMORY.md 行级变更审计与撤销历史
└── logs/
```

### 代码仓库

```text
crates/metis-core/           # 领域契约、路径、配置、SQLite 存储、会话/队列、Skills 与 Memory 核心
crates/metis-agent/          # yoagent 适配、4 原语工具、安全门禁与权限策略、MCP 与脱敏
apps/metis-desktop/          # GPUI 桌面应用（G5 双主题 Shell、Backend、RuntimeBridge、Win32 集成）
assets/branding/             # Metis G5 品牌图标资源
docs/                        # 产品、架构、路线图与验收文档
```

## 快速开始

环境要求：Windows 10/11、Rust `1.96.0`（仓库内 `rust-toolchain.toml` 已锁定）。

```powershell
# 运行全量测试与静态检查
cargo fmt --all -- --check
cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings

# 构建并启动桌面端 Release 版本
cargo build --release -p metis-desktop --locked
.\target\release\metis.exe
```

常用调试环境变量：
- `METIS_HOME=<path>`：使用隔离主目录启动（运行态数据自动隔离至 `<METIS_HOME>/data`）。
- `METIS_SHARED_SKILLS_DIR=<path|none>`：覆盖或禁用 `~/.agents/skills` 公共技能目录。
- `METIS_THEME=obsidian|ceramic|system`：强制指定 G5 渲染主题。

首次启动后，在右上角「更多 -> 设置」中配置 OpenAI Compatible 模型地址、模型名与 API Key（密钥存于 Windows Credential Manager）即可使用。

## 文档导航

| 文档 | 内容 |
| --- | --- |
| [AGENTS.md](AGENTS.md) | 面向 AI Agent 与开发者的工程规范、红线与验证门禁 |
| [docs/product.md](docs/product.md) | 产品理念、核心交互、记忆与技能体验及 Non-Goals |
| [docs/architecture.md](docs/architecture.md) | 分层架构、权限安全模型与架构决策（ADR） |
| [docs/implementation-plan.md](docs/implementation-plan.md) | 已完成里程碑与下一阶段演进路线 |
| [docs/validation.md](docs/validation.md) | 自动化测试门禁与 Windows 实机验收清单 |
