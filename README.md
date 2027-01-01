# Metis · *a freehand agent*

> 以简驭繁  随心而动
>
> *Minimal harness   Practical wisdom*

**Metis（墨提斯 / Μῆτις）** —— 寓意实践智慧与灵活应变。一款践行极简主义的原生桌面端 Agent 工具，使用 Rust + GPUI + yoagent 构建。

按下全局热键（默认 `Alt + Shift + X`）即可随时呼出，延续当前对话，完成问答、翻译、本机文件与命令协作，或结合记忆、技能与 MCP 完成复杂多步任务。

## 核心理念

- **薄 Harness、强模型**：随着 AI 模型持续变强，宿主不需要复杂的意图路由、固定工作流模板或几十个窄口径专有工具。给模型 4 个通用原语，把「机巧权变」交还给模型本身。
- **4 原语内核 + 双轨扩展**：
  - 内置工具固定为 4 个通用原语：`read_file`、`write_file`、`edit_file`、`shell`。
  - **知识与流程扩展（Skills）**：基于标准 `SKILL.md` 渐进披露；内置 `find-skills` 与 `create-skill` 两个种子技能（首次启动落盘至 `~/.metis/skills`），`/` 菜单仅展示内置命令与专属技能，同时后台自动兼容 `~/.agents/skills` 公共技能库（支持 `/skills` 原地检索）。
  - **外部服务扩展（MCP）**：桌面端仅支持 Streamable HTTP，可管理多个 MCP 服务、独立凭据引用与工具白名单；发现目录仅用于勾选，保存后只授权白名单内工具。推荐使用 [Magpie](https://usemagpie.ai/docs/zh/mcp-router) 作为可选 Hub 服务，非强制依赖。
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

### 首次配置模型

1. 打开右上角「更多 → 模型设置…」，点击「添加服务商」。
2. 选择 DeepSeek、OpenAI、OpenRouter 或阿里云百炼（北京）预设，或选择「自定义服务商」。核对名称和 OpenAI 兼容接口的 Base URL，再填写 API Key。密钥保存在 Windows Credential Manager。
3. 点击「添加模型」，输入模型 ID 后按 Enter。也可以点击「拉取列表」，筛选并勾选多个模型，再点击「添加」。如果服务商不支持列举模型，可直接输入 ID。
4. 点击「保存」。如需验证连接，先在详情页点选测试目标，再点击「测试连接」。测试成功后仍需保存更改。

日常切换模型可用输入框右下角的模型菜单、`/model` 或设置首页的「当前模型」。服务商详情中的「测试目标」只用于连接测试。

### 配置 MCP 服务

1. 打开「设置 → MCP」，点击「添加服务器」，填写服务名与 Streamable HTTP Endpoint URL，可选填写 Bearer Token；Token 仅保存在 Windows Credential Manager。推荐使用 [Magpie](https://usemagpie.ai/docs/zh/mcp-router) 作为可选 Hub，也可改用其他名称或添加多个服务。
2. 点击「测试连接 / 刷新工具」获取工具目录；发现工具不会自动授权。
3. 按需勾选允许 AI 调用的工具，高权限工具请谨慎确认后再勾选。点击「保存」后仅白名单内工具生效；刷新后可移除已改名或下线的已选项。

桌面端仅支持 Streamable HTTP，不提供 stdio 配置入口。

## 文档导航

| 文档 | 内容 |
| --- | --- |
| [AGENTS.md](AGENTS.md) | 面向 AI Agent 与开发者的工程规范、红线与验证门禁 |
| [docs/product.md](docs/product.md) | 产品理念、核心交互、记忆与技能体验及 Non-Goals |
| [docs/architecture.md](docs/architecture.md) | 分层架构、权限安全模型与架构决策（ADR） |
| [docs/implementation-plan.md](docs/implementation-plan.md) | 已完成里程碑与下一阶段演进路线 |
| [docs/validation.md](docs/validation.md) | 自动化测试门禁与 Windows 实机验收清单 |
| [CONTRIBUTING.md](CONTRIBUTING.md) | 分支策略、Conventional Commits 与 SemVer 发版规范 |
| [CHANGELOG.md](CHANGELOG.md) | 版本变更记录 |

## 致谢（Acknowledgements）

Metis 的实现与设计离不开以下优秀的开源项目与开放标准：

### 核心开源依赖

- **[GPUI / Zed](https://github.com/zed-industries/zed)**（Apache-2.0）：高性能原生 GPU 渲染 UI 框架，支撑 Metis G5 桌面壳与双主题体验。
- **[yoagent](https://github.com/yologdev/yoagent)**（MIT）：原生 Rust Agent 执行内核、流式工具循环与跨平台文件原语。
- **[Tauri (`tray-icon` / `global-hotkey`)](https://github.com/tauri-apps)**（MIT / Apache-2.0）：系统托盘与全局热键集成。
- **[Tokio](https://github.com/tokio-rs/tokio)**（MIT）与 **[reqwest](https://github.com/seanmonstar/reqwest)**（MIT / Apache-2.0）：异步运行时与 HTTP / SSE 传输。
- **[pulldown-cmark](https://github.com/raphlinus/pulldown-cmark)**（MIT）：高性能 GFM Markdown 解析。
- **[rusqlite](https://github.com/rusqlite/rusqlite)**（MIT）与 **SQLite**（Public Domain）：本地会话、消息持久化与 FTS5 离线全文检索。
- **[windows-rs](https://github.com/microsoft/windows-rs)**（MIT / Apache-2.0）：Win32 窗口、Credential Manager、DPI 与 Job Object 平台绑定。
- 以及 Rust 生态中的 [serde](https://github.com/serde-rs/serde)、[tracing](https://github.com/tokio-rs/tracing)、[image](https://github.com/image-rs/image)、[chrono](https://github.com/chronotope/chrono) 等基础库。

### 设计灵感与开放标准

- **Microsoft Freehand** 与 **Pi Agent**：「薄 Harness、强模型、少量通用原语」的核心架构理念。
- **[Agent Skills 开放生态（skills.sh）](https://skills.sh/)** 与 **[Model Context Protocol（MCP）](https://modelcontextprotocol.io/)**：标准 `SKILL.md` 渐进披露与外部工具协议。
- **Orca**：文件优先的分层记忆（`SOUL.md` / `MEMORY.md` / 行级审计撤销）与极简桌面交互参考。

## 开源协议（License）

本项目采用 **[MIT License](LICENSE)** 开源。

第三方依赖库各自遵循其原开源协议（主要为 MIT、Apache-2.0 及少量文件级 MPL-2.0 传递依赖）。使用或分发本项目的二进制文件时，请保留相应的版权与许可声明。
