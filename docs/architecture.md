# Metis 系统架构与技术决策

[返回首页](../README.md)

## 1. 分层架构与 Workspace 拓扑

Metis 采用纯原生 Rust 三层 workspace 架构，无 Node / Python 宿主依赖。

```text
apps/metis-desktop          (GPUI 0.2.2 壳、G5 双主题 UI、Win32 平台层、Backend & RuntimeBridge)
        |
        +---> crates/metis-agent   (yoagent 0.28.4 适配、4 原语工具、安全门禁、MCP 隔离、日志脱敏)
        |             |
        +-------------+---> crates/metis-core   (零 UI/Agent 依赖：契约、路径、配置、SQLite、Skills、Memory)
```

### 各 Crate 职责

| Crate | 核心模块 | 职责边界 |
| --- | --- | --- |
| `crates/metis-core` | `contracts`, `paths`, `config`, `mcp_import`, `command`, `session`, `run`, `queue`, `events`, `store`, `skills`, `memory` | 稳定跨 crate 契约、目录解析与硬保护分类、TOML 配置、SQLite + FTS5 持久化与崩溃恢复、标准 `SKILL.md` 多目录扫描、分层 Markdown 记忆与行级审计撤销。严禁引入 `gpui` 或 `yoagent`。 |
| `crates/metis-agent` | `adapter`, `provider`, `policy`, `builtin_tools`, `receipt`, `mcp`, `search`, `connection`, `redact`, `secret` | `yoagent 0.28.4` 封装、OpenAI Compatible 流式适配、4 个内置原语工具（复用 `yoagent` 3 文件工具 + 跨平台宿主 `shell`）、`MetisToolPolicy` 双模式门禁、记忆写保护钩子、MCP Streamable HTTP 与本地 stdio 连接（`JobStdioTransport` 支持 `cwd`、PATHEXT 程序解析与批处理直传、完整发现目录与工具白名单过滤、环境清洗与 Job Object 子进程树回收）、敏感信息脱敏。 |
| `apps/metis-desktop` | `backend`, `runtime`, `credentials`, `settings`, `state`, `markdown`, `platform/windows/*`, `ui/*` | Tokio 后台运行时与 `RuntimeBridge`、Windows Credential Manager 凭据存取、单实例唤醒、全局热键、系统托盘、G5 双主题与矢量图标、`pulldown-cmark` 渲染与 CJK 避头尾排版。 |

## 2. 运行时数据流与并发模型

1. **线程分离**：GPUI 主线程只负责渲染与交互状态；所有模型流式请求、SQLite 读写、MCP 连接与工具执行运行在 `RuntimeBridge` 持有的 Tokio 多线程运行时中。
2. **事件驱动**：`Backend` 将状态快照（`StateSnapshot`）、流式文本增量、工具审批请求、来源链接与通知通过单条无界通道转发为 `PlatformEvent::Backend`，由 GPUI 前台任务统一消费并刷新界面。
3. **会话与运行态分离**：窗口隐藏（`SW_HIDE`）不销毁 `Backend` 或正在执行的任务；切换会话不会中止后台会话的运行。每轮运行按需构建 `AgentAdapter` 并动态组装最新 System Prompt（核心指令 + `SOUL.md` + `MEMORY.md` + 专题列表 + `<available_skills>` 轻量索引），确保记忆和技能改动在下一轮即刻生效。
4. **队列与实时调整**：忙时按 `Enter` 由 `metis-core` 的应用层队列托管（可编辑、删除、异常暂停），待当前轮终态后逐条派发；用户按 `Ctrl + Enter` 时再经 `yoagent` 的 `steer` 通道在执行边界注入指令。
5. **原地重做（Regenerate）**：`Store::truncate_for_regenerate` 原子截断指定 AI 回复及其后续轮次消息与运行记录，随后基于截断后的真实历史重新发起推理，重启后状态保持一致。

### 2.1 桌面命令与持久化

- 启动恢复时批量读取队列和暂停标志，保留空队列的显式暂停状态。显式标志优先于旧队列行的标志，异常退出后仍按恢复规则暂停待发消息。离线压力测试可运行 `cargo run --release --locked -p metis-desktop --example p32_perf`。
- `RuntimeBridge` 按入队顺序执行桌面命令，阻塞操作交给 Tokio 的 `spawn_blocking`。命令结果走 `PlatformEvent::Ui`，与后端快照的到达顺序不作假设。提交前核对当前会话，发送成功时保留发送后新输入的内容。
- 草稿和滚动位置按会话合并，停止输入约 40 ms 后写盘。发送、切换等命令记录入队时的写入序号，只处理该序号之前及当时的更新。隐藏时请求保存，退出时限时等待队列排空。
- `/resume` 由独立消费者读取最新查询，界面按请求编号、查询词和会话版本接收结果。历史摘要变化时使缓存失效。摘要复用搜索返回的最新运行状态，每批最多查询 500 个会话的草稿标志。
- 每个 `TextDelta` 照常经过协调器并转发给界面。正文和运行进度约每 90 ms 保存，审批、工具、取消和终态等非文本转换立即尝试保存。硬崩溃时可能丢失尚未写盘的增量，定时周期不构成落盘时限保证。
- 工作区切换与显式重定位命令（`SetWorkspace` / `PickWorkspaceFolder`，均携带 `relocate` 标记）与草稿写入共用同一有序桥接队列：先冲刷该序号之前的草稿，再在后台执行目录校验、会话切换/原地修复与持久化；文件夹选择器在独立 STA 线程调用 Windows `IFileOpenDialog`（`FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM`），结果通过 `UiEvent::WorkspacePick` 按请求编号回传，`WorkspaceChangeView` 以 `created_new` / `relocated` 区分新建会话与原地修复，不阻塞 GPUI 主线程。
- SQLite schema v4 在两张附件表新增可空 `file_source`。旧图片来源为空，外部文件保存名称和内容快照，工作区引用保存根目录、相对路径及正文范围。模型请求只包含引用的相对路径，文本快照按用户材料传递，视觉能力检查只针对图片。
- SQLite schema v3 为 `sessions` 增加可空列 `workspace_root`（旧库升级后为 `NULL`，语义等同内置默认工作区 `<home>/workspace`）；`SessionInfo.workspace_root` 带 serde 默认值以兼容旧数据。`SessionCoordinator::set_session_workspace` 与 `Store::update_session_workspace` 原子更新内存与持久化状态，历史摘要与 FTS 检索结果一并携带工作区根目录。
- 主编辑框粘贴时 UI 线程只记录 Windows 剪贴板序号（`GetClipboardSequenceNumber`）并写入稳定插入锚点，后台线程按序号二次校验后读取快照；每个剪贴板全局格式在 `GlobalLock`/复制前先按 `GlobalSize` 限量（图片 10 MB、HTML 16 MB、文本 4 MB），避免在主线程无上限复制。连续粘贴按粘贴顺序而非解码完成顺序结算，锚点被编辑删除或会话切换时取消对应待处理项。带图片的提交通过 `SessionCoordinator::submit_message_immediate` 在同一把锁内原子决定立即启动或拒绝（绝不进入无法保存附件的队列）。视觉能力优先取配置中的显式 `image_input`，否则尝试未知兼容服务；仅在 HTTP 400/415/422 且响应明确指出图片/视觉输入被拒绝时写入 `app_state` 记住该服务商+模型+端点的拒绝，关闭 yoagent `image_input` 使后续文字追问用文字说明代替历史图片。

离线验证可运行 `cargo run --release --locked -p metis-desktop --example p0_perf`。测试使用回环模型、临时数据库和内存凭据。设置 `METIS_SHARED_SKILLS_DIR=none` 可隔离机器上的共享技能。

### 2.2 渲染与快照缓存

- 会话保留完整消息列表。默认从底部开始布局最近 48 条消息，高窗口按需增加。上滚接近已加载区域顶部时，每次向前加载最多 48 条，用实测高度补偿滚动位置。底部不保存锚点，历史前缀尚未布局时保存 `row:<行内位移>:<消息 ID>`。旧版有符号像素偏移仍按完整列表布局恢复。
- 每个会话视图按消息 ID 和完整原文复用 Markdown 语法树。渲染和复制选区使用同一解析结果。字体、颜色、折行和选区仍随当前窗口计算。缓存最多 512 条、原文合计 1 MiB，超出时正常解析。语法树自身的内存另计。切换会话、截短或清空历史时释放缓存。
- 对话与翻译的文本分片立即追加，直到 GPUI 下次渲染只发一次增量刷新请求。渲染时根据最新阅读位置决定是否跟随对话滚动。快照、审批和终态事件独立处理。
- 普通状态快照复用当前后端的记忆和技能视图（`CachedMemorySkills`），每次检查已知文件和目录（含 `memory/journal/`）的修改时间与大小并比对 `config.disabled_skills` 黑名单，最多复用 2 秒。写入或撤销记忆、工具完成、切换技能启停和手动刷新时使缓存失效。外部变更若未改变已跟踪的元数据，需等缓存过期后的下一次快照或手动刷新。每轮实际派发都重新读取记忆并发现技能（按 `excluding_disabled` 过滤停用项），技能命令展开与系统提示词共用本轮目录。

运行 `cargo run --release --locked -p metis-desktop --example p1_perf` 可对照解析耗时、检查模拟帧内刷新请求数，并测量快照与显式刷新的耗时。该程序不测量 GPU 帧率。

## 3. 目录隔离与权限安全模型

### 3.1 本地路径与资产分类

- **用户主目录**（`~/.metis/`，可由 `METIS_HOME` 覆盖）：存放 `config.toml`、`SOUL.md`、`MEMORY.md`、`memory/`、`skills/`、`workspace/`。
- **公共技能目录**（`~/.agents/skills/`，可由 `METIS_SHARED_SKILLS_DIR` 覆盖或设为 `none` 禁用）：自动扫描并与 `~/.metis/skills/` 合并去重，同名时 `~/.metis/skills/` 优先生效。
- **运行态目录**（Windows `%LOCALAPPDATA%\metis\`，隔离模式 `<METIS_HOME>/data`，可由 `METIS_DATA_DIR` 覆盖）：存放 `metis.db`、`memory-history.json` 与日志。
- **凭据存储**：API Key、MCP Token 与 stdio MCP 环境变量值仅保存在 Windows Credential Manager，配置文件只存引用名（`credential_ref` / `env_refs`）。
- **本地资产打开边界（`Backend::open_local_asset_path`）**：打开前经词法归一化与 canonicalize 解析，并按平台规则做大小写不敏感的路径边界校验；仅放行 `SOUL.md`、`MEMORY.md`、`memory/` 专题与 `memory/journal/` 月志文件，以及已发现的技能目录和 `SKILL.md`（含合法符号链接/junction 技能目录），拒绝 `config.toml`、`data_dir` 及 `..` 或符号链接越界逃逸。缺失的 `SOUL.md` 会先写入默认模板，`MEMORY.md` 与目录在打开前自动确保已初始化。
- **逐会话工作区**：每个会话可持久化自定义工作区根目录（`workspace_root`），默认与旧会话均为 `<home>/workspace`。`AppPaths::validate_workspace_root` 在 canonicalize 后拒绝缺失/文件/相对路径、磁盘根目录、`home_dir`（含配置、技能、记忆）、`data_dir`、共享技能目录及其祖先目录，并拒绝解析后指向受保护位置的符号链接以及被重定向到受保护位置的默认工作区；`Backend` 在会话启动/派发/重试/重生成与队列恢复前重新校验，缺失或失联根目录返回显式「工作区不可用」错误而非回退默认根目录，活动运行与排队任务固定使用启动时捕获的根目录快照（`workspace_dir` 设为校验后的实际根目录）。`Backend::set_session_workspace` 对已有消息/运行/队列的会话仍始终新建会话；仅 `Backend::relocate_session_workspace` 在原会话内修复失效工作区，且要求原根当前不可用、目标根通过相同安全校验、该会话无活动运行（同时检查 coordinator 与 runtime `active_runs`）；修复保留历史、草稿与队列，非空队列强制暂停，不触发任何隐式派发。

### 3.2 工具访问权限矩阵

| 目标路径 / 操作 | `read_file` | `write_file` / `edit_file`（限制访问） | `write_file` / `edit_file`（完全访问） | `shell` |
| --- | --- | --- | --- | --- |
| 会话工作区 `workspace/**`（默认或已校验自定义根） | 自动放行 | 自动放行 | 自动放行 | 只读及工作区内操作放行；系统变更/越界写入审批 |
| `MEMORY.md` & `memory/**` | 自动放行 | 自动放行（强制脱敏 + 防误删 + 自动审计） | 自动放行（强制脱敏 + 防误删 + 自动审计） | 放行只读检查；保护字面量拦截 `config.toml`/`memory-history.json` |
| `~/.metis/skills/**` & `~/.agents/skills/**`（含符号链接） | 自动放行 | 触发审批（防提示词注入篡改技能） | 自动放行 | 放行读取与查看；变更/执行受限命令按规则审批 |
| `SOUL.md` | 自动放行 | 触发审批（防静默篡改人设） | 自动放行 | 同上 |
| `~/.metis/config.toml`、未放行根目录配置文件 | 自动放行（只读） | 硬拒绝 | 硬拒绝 | 仅放行纯只读查询；写/改/重定向硬拒绝 |
| `metis.db`、`memory-history.json`、`data_dir/**`（`%LOCALAPPDATA%\metis\`） | 硬拒绝 | 硬拒绝 | 硬拒绝 | 硬拒绝 |

### 3.3 不可违背的运行时安全不变量

1. **停止原因门禁与截断同步中止**：通过 `yoagent` 的 `ExtensionMode::Required` + `before_tool` 钩子，按 `tool_call_id` 定位对应助手消息快照校验 `StopReason::ToolUse`。若为 `StopReason::Length`，直接拒绝工具并同步调用 `abort()` 终止循环，杜绝模型收到拒绝文本后重试或编造成功。
2. **记忆写入三重护栏**：
   - **密钥拦截**：阻止将常见密钥格式（`sk-...`、`ghp_...`、`AKIA...`、PEM 私钥、`Bearer` 令牌）及当前运行态配置的活跃模型 Key / MCP Token 写入记忆文件。
   - **防批量清空**：当 `MEMORY.md` 原有 `>= 3` 条事实时，单次写入/编辑若导致剩余原有事实不足一半，直接拒绝并提示模型改用定向 `builtin__edit_file`。
   - **可撤销审计**：每次成功修改 `MEMORY.md` 自动追加行级 diff 到 `memory-history.json`（保留最近 200 条），支持一键还原。
3. **审批超时隔离**：工具进入 `WaitingApproval` 后暂停整轮运行超时计时，避免用户思考期间误触发超时。
4. **子进程生命周期治理**：`builtin__shell` 与 stdio MCP 子进程启动前剥离敏感环境变量，并挂载至 Windows Job Object（`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`）或 Unix 进程组，确保超时、取消或主进程异常退出时整棵子进程树被回收，不留孤儿进程。
5. **工具回执防重放**：`ToolReceipt` 按 `tool_call_id` 跟踪 `NotDispatched -> WaitingApproval -> Dispatched -> Completed / Denied / Failed / Unknown`，丢回执或中断时标记为 `Unknown / verifiable = false` 并保留原 ID，防止盲目重放外部副作用。

### 3.4 MCP 多服务隔离与授权模型

- **入口与互斥传输**：`McpServerConfig` 以 `mcp_servers` 保存多个服务；`transport`（`http` / `stdio`）显式区分传输并做互斥校验（HTTP 不得携带非空 `command`/`args`/`cwd`/`env_refs`，stdio 不得携带 `endpoint`）；`transport` 为空的遗留 TOML 只要 `endpoint` 非空即按 HTTP 处理，绝不执行遗留 `command`。服务名不区分大小写查重（复用 `validate_mcp_server_name` 与 `validate_env_var_name`）。
- **凭据生命周期与回滚**：每个 HTTP 服务独立持有 `credential_ref`（Bearer Token），stdio 服务以 `env_refs: BTreeMap<ENV_KEY, target>` 引用环境变量秘密；明文仅存 Windows Credential Manager（`default_credential_store` 在 Windows 始终返回 `WinCredentialStore`，不提供环境变量切换或文件存储后门；自动化测试通过 `Backend::open`/`RuntimeBridge::start_at` 注入 `MemoryCredentialStore`）。`stage_mcp_server` 为保存与草稿测试统一构造 `McpServerConfig` 与内存明文 `env_values`：批量写入凭据时先快照旧值，任一写入或配置校验/`config.toml` 落盘失败即逆序回滚全部已写凭据；配置保存成功后才清理未被 `credential_ref` 或任何 `env_refs` 引用的 `metis/mcp/` 前缀目标。`McpSettingsInput`/`StagedMcpServer`/`ImportedMcpServer` 等含明文容器均使用遮罩 `Debug`。
- **stdio 执行信任门禁与构造统一**：`mcp_execution_fingerprint` 对服务名（小写）、`command`、逐项 `args`、`cwd` 及排序后的环境变量键与值做 SHA-256 摘要，信任映射持久化于 SQLite `app_state`（`MCP_TRUST_STORE_KEY`）。未受信 stdio 绝不进入 `reconcile_mcp_runtime` 的 `desired` 集合（已有旧连接同步断开移除并从不挂到模型适配器），状态为 `McpStateView::AwaitingTrust`。首次测试（`confirm_execution=true`）、确认启用（`set_mcp_enabled_confirmed(..., true)`）才会写入信任；保存会清除与新指纹不匹配的旧信任，删除服务移除信任。`build_agent_mcp_config` 统一测试、保存后运行、启动恢复、刷新/重连与真实工具调用的 `AgentMcpServerConfig` 构造路径；`test` 的隔离连接在返回报告前始终 `disconnect()`。
- **程序解析与进程回收**：`resolve_stdio_program` 对裸命令名只在宿主 `PATH` 中的绝对目录（过滤相对/空 PATH 项，绝不将 `cwd` 插入搜索路径以防工作目录同名程序抢占）按 `PATHEXT` 优先级将 `npx` 等裸名解析为具体 `.cmd`/`.exe` 文件；仅含路径分隔符的显式相对路径（如 `.\tool.exe`）相对 `cwd` 解析，绝对路径直接使用（优先 PATHEXT 扩展而非无扩展名 sh shim），随后直接将解析路径与逐项 `args` 传给 `tokio::process::Command`（Windows `.cmd`/`.bat` 由标准库安全批处理转义，绝不自行拼接 `cmd /c`），设置 `CREATE_NO_WINDOW` 与绝对 `cwd` 校验，环境经 `apply_sanitized_env` 清洗后注入显式 `env`，并绑定 `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`（`.cmd` 孙进程同样入 Job 回收）；子进程环境凭据加入模型侧活跃秘密列表用于输出脱敏。
- **隔离与混合运行**：运行时各启用且受信的服务独立维护连接与目录，签名包含传输类型、`command`、`args`、`cwd`、环境与工具白名单，仅连接身份变化的服务重连，其余不受影响；HTTP 跨域重定向不转发凭据。推荐 [Magpie](https://usemagpie.ai/docs/zh/mcp-router) 作为可选 Hub 服务，非强制依赖。
- **发现与授权分离**：`McpService::discovered_tools()` 返回最近一次成功发现的全量工具（原始名称与描述），仅经 `McpTestReport.catalog` 供设置展示；模型可见目录仍由 `ToolPolicy` 按该服务 `allowed_tools` 过滤。测试连接/刷新不写配置、不改授权；保存时后端按逗号/分号/空白解析并去重 `allowed_tools`，仅为启用服务构建白名单策略。白名单即模型可调用的 MCP 工具范围，高权限工具应按需勾选并确认风险。
- **目录选择与防御**：`ui/mcp_tools.rs` 拒绝含空白、分隔符或控制字符的工具名，以及与同批发现中其他工具仅 ASCII 大小写不同或完全重复的名称（与 `ReadOnlyToolPolicy` 的小写匹配一致），保证选中项 `join(", ")` 经后端解析完整往返且不扩权；取消勾选与移除始终允许，过滤后的批量选择只作用于当前可见条目。目录只显示短描述预览，完整名称与描述保留在悬停提示中。

## 4. 桌面 UI 架构（G5 Shell）

- **双主题 Token（`ui/theme.rs` + `ui/appearance.rs`）**：通过 `ResolvedTheme::{Obsidian, Ceramic}` 驱动全局 `ThemePalette`，支持 `System / Ceramic / Obsidian` 持久化偏好与 `METIS_THEME` 环境变量覆盖。
- **矢量图标契约（`ui/icons.rs`）**：统一使用 `UiIcon` 枚举和 GPUI `PathBuilder` 渲染 1.5px 描边/填充矢量路径，消除系统字体缺字与 DPI 模糊问题。
- **GFM Markdown 与 CJK 排版（`markdown.rs` + `ui/markdown_view.rs` + `ui/text_layout.rs`）**：使用 `pulldown-cmark 0.13` 解析完整 GFM；`text_layout.rs` 绕过 GPUI 默认 `LineWrapper`，自行度量字形宽度并执行中英文避头尾断行，保持字节偏移、点击定位与多块选区严格对齐。
- **Win32 平台层（`platform/windows/*`）**：封装多屏 DPI 位置恢复、全局热键、命名管道单实例、系统托盘、`ShellExecuteW` 本地路径/安全 URL 打开、后台 STA 文件夹选择器，以及窗口 `WS_EX_APPWINDOW & !WS_EX_TOOLWINDOW` 样式与双尺寸图标资源绑定。
- **输入框工具栏与工作区菜单（`ui/mod.rs` + `state.rs`）**：左侧控件顺序固定为加号、仅图标访问模式盾牌（受限为 `Shield`、完全访问为琥珀色带感叹号的 `ShieldAlert`，均取 `ThemePalette` 对应色板）、文件夹图标与工作区名称；工作区与模型标签按可用宽度预算截断，`ToolbarFocusState` 管理 `Tab`/`Shift + Tab` 与方向键 roving focus；工作区菜单在输入框上方渲染，展示折行完整路径、选择文件夹、恢复默认（默认时禁用）及不可用时的「重新定位原工作区…」（原根不可用且无活动运行才可用，运行中禁用），支持 `↑`/`↓`/`Enter`/`Space`/`Esc`，不可用时切换为警告色；`Esc` 优先级保持输入法组字 -> 命令菜单 -> 输入框弹出菜单 -> 临时卡片 -> 隐藏窗口。

- **模型设置（`ui/mod.rs`、`ui/model_settings.rs`）**：`MetisView` 在设置打开时单独渲染设置页。`Panel` 管理详情、浮层、待添加模型及请求状态。模型编辑字段与 MCP 表单分别同步，后台快照不会重置模型草稿。测试、拉取和保存通过 `RuntimeBridge` 交给 `Backend`。复用密钥须匹配已有服务商及其端点。测试目标变化后丢弃迟到的旧测试结果，关闭添加浮层后丢弃未完成的拉取结果。
- **MCP 设置（`ui/mcp_settings.rs`、`ui/mcp_tools.rs`）**：首页提供「粘贴 JSON 导入」与「添加」；详情可切换 stdio / HTTP，argv 与 env 逐行增删（`FieldId::McpArg(i)`/`McpEnvKey(i)`/`McpEnvValue(i)` 复用单 EntityInputHandler IME/选区与遮罩，未使用池槽位不构建布局），环境值默认遮罩。`CatalogTarget`/`CatalogKey` 绑定完整执行身份（非可逆摘要），`TestGate` 按 `request_id` 与当前执行身份双重丢弃迟到结果。确认弹窗（`Popup::TrustTest`/`TrustEnable`）与导入弹窗（`Popup::ImportJson`）均经 `close_mcp_popup` 关闭并清理临时秘密，`Esc` 先关弹窗再退详情/首页。弹窗卡片统一固定标题栏与底部操作栏，仅中间内容区（`mcp-popover-scroll`）独立滚动，避免长命令/长参数把确认按钮挤出可视区；导入候选摘要按真实字形宽度二分截断补 `…`，弹窗说明文字与详情提示复用 `text_layout::layout_text` 做 CJK 避头尾折行。工具目录刷新只更新发现目录，不清空已选草稿（但执行配置变更会清空旧授权）；工具目录复用 `FieldId::McpAllowedTools` 搜索，支持仅看已选、分组折叠与当前可见项批量勾选，已选但未发现的工具可移除；目录行只显示短描述预览，完整名称与描述保留在悬停提示中。
- **记忆与技能设置（`ui/memory_skills.rs`、`ui/memory_pages.rs`、`ui/skills_directory.rs`）**：`Panel` 维护「首页 → 详情 → 浮层」分层状态机，`FieldId::MemoryFilter` / `FieldId::SkillFilter` 分别驱动长期记忆与技能目录筛选，`Esc` 逐层返回（先关浮层、再退详情回首页、最后退出设置）。启停开关按 `AppConfig.disabled_skills` 持久化黑名单，模型上下文与斜杠候选经 `SkillCatalog::excluding_disabled` 过滤；行内开关乐观更新本地状态，经 `UiCommand::SetSkillEnabled` 交 `RuntimeBridge` 后台写盘，再由 `UiEvent::SkillToggle` 回执结算（失败时恢复状态并提示错误）。

## 5. 架构决策记录（ADR）

- **ADR-01：原生 Rust + `yoagent 0.28.4` 内核**
  放弃 Node/Python 子进程宿主方案，直接在 Rust 进程内管理多会话 `AgentAdapter`、流式事件、运行中 `steer` 与安全钩子，换取毫秒级冷启动与单一二进制分发。
- **ADR-02：薄 Harness——冻结 4 原语 + 双轨扩展（Skills + MCP）**
  借鉴 Freehand 与 Pi 的设计哲学，复用 `yoagent` 原生跨平台 3 文件工具（共享 `ReadLog` 防半读覆盖）+ 自研跨平台宿主 `shell` 工具作为唯四内置原语；外部知识归 Skills，外部服务归 MCP。
- **ADR-03：文件优先分层记忆 + 主流 `~/.agents/skills` 公共目录兼容**
  借鉴 Orca 机器人的纯文本资产架构，使用 `SOUL.md`、`MEMORY.md`、`memory/<topic>.md` 与宿主审计栈替代黑盒向量数据库；默认扫描 `~/.agents/skills` 与 `~/.metis/skills` 且遵循标准 `SKILL.md` 渐进披露，保证主流 Agent 用户零迁移成本。
- **ADR-04：GPUI `0.2.2` 原生窗口 + G5 双主题与自研 CJK 断行**
  以原生 GPU 渲染实现轻量桌面壳，通过集中式 `ThemePalette`、`UiIcon` 矢量路径与自研 `text_layout.rs` 补齐 GPUI 在双主题切换、Windows 图标字形与中文标点避头尾上的原生短板。
