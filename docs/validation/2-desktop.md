# Phase 2 验证记录：本地连续性、并发隔离与 MCP 集成（apps/metis-desktop）

- 日期：2026-12-30
- 分支：`trevanzhang/impl-mvp`（提交见该分支最新提交）
- 环境：Windows 11 Pro 10.0.26300，x86_64-pc-windows-msvc，rustc 1.96.0 / cargo 1.96.0
- 阶段：Phase 2（桌面端接入 `metis-core` 与 `metis-agent`，`yoagent = "=0.28.4"` 保持精确锁定）
- 结论：**本地回环自动化证据全部通过；真实模型 API、真实 Magpie MCP 与完整桌面 UI 手工交互（中文 IME、托盘、快捷键、真实凭据写入）尚未实测，不记为通过。**

## 1. 证据分层与总览

| 证据层 | 状态 | 说明 |
| --- | --- | --- |
| 本地模拟（回环 OpenAI SSE + 回环 MCP HTTP + 内存凭据 + 临时 SQLite） | 通过 | 15 个桌面 E2E 测试覆盖配置、重启恢复、`/new`/`/resume`、跨会话并发、队列、取消、失败/截断、翻译隔离、MCP 搜索、连接测试、崩溃恢复、清历史；`cargo test --workspace --locked` 共 197 个测试通过 |
| 桌面单元测试 | 通过 | `metis-desktop` 76 个单测：凭据编解码与脱敏、字段掩码映射、输入编辑、状态机、平台辅助、后端辅助函数 |
| Agent 扩展回归 | 通过 | `metis-agent` 48 个测试，原 42 个测试保持全绿，新增 6 个（3 个 `phase2_extensions` + 3 个单位测试） |
| Release 隔离冒烟 | 通过（脚本化启动/退出） | `target/release/metis.exe` 在临时 `METIS_HOME` 下创建目录与 SQLite DB、单实例生效、退出码 0、无残留进程；未通过托盘菜单点击退出 |
| 真实模型（OpenAI Compatible） | 未测 | 需用户在设置面板填写真实 Base URL、模型名与 API Key，并执行“测试连接”和问答 |
| 真实 Magpie / MCP | 未测 | 需真实 Magpie HTTP Endpoint 与可选 Bearer Token；本次仅用本地回环 MCP 替身 |
| 完整桌面 UI 手工交互 | 未测 | 设置三页签、翻译卡、鼠标聚焦、中文 IME、Ctrl+V/C/A、掩码显示、停止按钮、工具步骤展开、来源链接、清除历史确认等仅完成代码与单元级验证 |

## 2. 实现与绑定方式

### 2.1 凭据存储（`apps/metis-desktop/src/credentials.rs`）

- `CredentialStore` trait：`get` / `set` / `delete` / `exists`；生产使用 Windows 原生 `Win32_Security_Credentials`（`CredWriteW` / `CredReadW` / `CredDeleteW`），类型 `CRED_TYPE_GENERIC`，持久化范围 `CRED_PERSIST_LOCAL_MACHINE`。
- 规范 target 名：模型 API Key 为 `metis/model/api_key`；MCP token 为 `metis/mcp/<server>/token`（默认服务器 `magpie` 对应 `metis/mcp/magpie/token`）。
- `~/.metis/config.toml`（测试时为 `<METIS_HOME>/config.toml`）只保存 `credential_ref`，不保存明文密钥或 token；错误信息与 `Debug` 输出不包含密钥内容。
- 测试注入 `MemoryCredentialStore`；Windows 原生存储用唯一临时 target 做真实读写删往返单测，不触碰默认生产 target。

### 2.2 统一后端运行时（`apps/metis-desktop/src/runtime.rs`、`src/backend.rs`）

- `RuntimeBridge` 持有后台 Tokio 多线程 runtime 与 `Backend`，平台事件通道新增 `PlatformEvent::Backend(BackendEvent)`；`Backend` 与 GPUI 无关，可在测试中直接用 `Backend::open(paths, credentials, event_tx)` 驱动。
- `Backend::open` 启动顺序：
  1. `AppPaths::resolve()` 解析三层目录（支持 `METIS_HOME` / `METIS_DATA_DIR`）并创建目录；
  2. `Store::open` 打开 SQLite；`ConfigStore` 加载/初始化 `config.toml`，损坏配置保留默认并给出启动 Notice；
  3. 调用 `Store::recover_after_crash`：执行中的 `Running`/`WaitingApproval` 运行转为 `Unverified`，已派发未确认的 tool call 转为 `Unknown`，命中的队列暂停；
  4. 恢复会话列表、持久化队列和上次活跃会话；
  5. 在后台按配置启动 MCP 服务；启动与普通聊天不等待 MCP 握手。
- 模型设置：`save_model_settings` 校验 Endpoint / 模型名称，把新 API Key 写入 `metis/model/api_key` 并更新 `credential_ref`；`clear_model_key` 删除凭据并清空引用；`test_model_settings` 调用 `metis_agent::test_model_connection`（非流式 `max_tokens: 1`）返回结构化结果与耗时。
- MCP 设置：`save_mcp_settings` 支持启用开关、服务器名（默认 `magpie`）、HTTP Endpoint、可选 Bearer Token、白名单工具（默认 `web_search, web_fetch`）；token 写入 `metis/mcp/<server>/token`，配置只存引用。`test_mcp_settings` 在输入与已保存配置一致且已连接时走 `refresh`，否则用临时配置连接验证；两者均不阻塞聊天/翻译。
- 会话与运行：
  - `submit_message` 校验模型配置与密钥；同会话忙时写入 core 持久化队列（同步 SQLite），不占用第二路模型；空闲时直接启动 `AgentAdapter`。
  - 同会话串行、跨会话并发：`active_runs` 按 `session_id` 隔离，每个 run 拥有独立 `AgentAdapter`、取消标志与流式缓冲；终态后执行 `dispatch_next` 派发未暂停队列的队首。
  - 按需重建：每个 run 通过 `RunRequest.with_history(history)` 将 SQLite 中非空 user/assistant 历史注入 `yoagent::Agent`，空闲时不常驻会话 Agent。
  - `steer(session_id, content)` 调用活动 `AgentAdapter::steer`；`cancel_active(session_id)` 取消活动 run 并保留已生成前缀内容；`edit_queued` / `delete_queued` / `pause_queue` / `resume_queue` / `retry_last` 管理队列与重试。
  - 失败、截断（`finish_reason=length`）与取消都会保存已生成内容、追加 system 提示（`本轮失败…` / `本轮输出被截断…` / `已取消本轮…`）并暂停队列；`failure_step` 按工具失败、连接类错误、其他模型错误分类，`retryable` 标记是否可重试。
- 独立翻译：`start_translation` 在内存中新建独立 session/run id 的 `AgentAdapter`，使用 `ReadOnlyToolPolicy::empty()`、不挂 MCP、系统提示只做翻译；事件为 `BackendEvent::Translation(Started/Delta/Finished)`，不写 SQLite、不进入主会话；只有 `commit_translation` 才通过 `TranslationContext` 生成消息并写入当前主会话。
- 清除历史：`clear_history` 取消全部运行、调用 `Store::clear_history`（`secure_delete` + `VACUUM`）并重置 core 协调器；UI 设二次确认。
- 绑定模型与 MCP 的方法清单：
  - 模型：`save_model_settings`、`clear_model_key`、`test_model_settings`、`ModelSettingsInput`、`ModelView`、`ConnectionTestResult`/`ConnectionErrorKind`。
  - MCP：`save_mcp_settings`、`clear_mcp_token`、`test_mcp_settings`、`McpSettingsInput`、`McpView`、`McpStateView`、`McpTestReport`。
  - 会话/队列：`new_session`、`switch_session`、`search_sessions`、`save_draft`、`save_scroll_anchor`、`submit_message`、`steer`、`cancel_active`、`edit_queued`、`delete_queued`、`pause_queue`、`resume_queue`、`retry_last`、`clear_history`。
  - 翻译：`start_translation`、`cancel_translation`、`commit_translation`。

### 2.3 Agent 最小向后兼容新增（`crates/metis-agent`）

- `RunRequest` 新增 `history: Vec<ChatMessage>` 与 `with_history`；`history_to_agent_messages` 过滤 system / 空内容，把持久化历史转为 `AgentMessage::Llm`；`run_turn` 在 `prompt` 前调用 `agent.replace_messages(restored_history)`，恢复多轮上下文且避免上一会话残留。
- 新增 `connection` 模块：`test_model_connection`、`test_model_connection_cancellable`、`ConnectionTestResult`、`ConnectionErrorKind`（`InvalidConfig`、`Network`、`Timeout`、`Auth`、`Forbidden`、`NotFound`、`RateLimited`、`Server`、`HttpStatus`、`Cancelled`），使用最小 `max_tokens: 1` 请求；错误消息不回显 API Key。
- `metis-core` 仅做向后兼容新增：`SessionCoordinator::{register_session, restore_queue, set_active_session, set_session_title, reset}`、`Store` 相关查询/恢复辅助，原有测试不修改且全绿。

### 2.4 桌面 UI 接入（`apps/metis-desktop/src/ui/mod.rs`、`src/ui/fields.rs`、`src/ui/input.rs`）

- 默认进入真实持久化会话；仅 `--demo` 保留 Phase 1A 模拟数据。
- 统一设置面板三个页签：模型（Base URL、模型名、API Key、测试连接、保存）、MCP（启用、服务器名、Endpoint、Bearer Token、白名单工具、测试连接/刷新工具、状态与工具数、保存）、快捷键（预设/自定义录制、冲突警告、写入统一配置）；可通过输入框右侧“配置模型”、更多菜单“设置”、托盘“快捷键设置”打开。
- 文本字段能力：设置面板与翻译卡每个字段独立 `InputState`/布局/边界，由 `active_field` 路由鼠标聚焦与键盘输入；支持中文 IME（UTF-16 偏移与 composition）、Ctrl+V/C/X/A、Backspace/Delete、左右方向键、Home/End；API Key 与 MCP Token 用 `•` 掩码显示并做字节映射，已保存时显示“已保存（留空保持不变）”，提供“清除密钥”。
- 主界面：模型未配置时输入框右侧显示“配置模型”，已配置显示真实模型名；未配置提交时提示并保留草稿；忙时显示独立“停止”按钮，`Ctrl+Enter` 调用 steer；队列可编辑/删除/暂停/继续；失败/截断显示失败步骤与原因并提供“重试”或“继续队列”；工具步骤可折叠展开，来源链接可点击；`/new`、`/resume` 走真实 SQLite；更多菜单含“清除本地历史”二次确认；翻译卡独立流式输出、复制、“加入当前对话”。
- `state.rs` 的 `LOCAL_COMMANDS` 只保留本地 `/new`、`/resume`，队列模型通过 `sync_from_server` 与服务端快照对齐。

## 3. 自动化验证结果

### 3.1 验收命令与结果

| 命令 | 结果 |
| --- | --- |
| `cargo fmt --all -- --check` | 通过（无输出差异） |
| `cargo check --workspace --all-targets --locked` | 通过 |
| `cargo clippy --workspace --all-targets --locked -- -D warnings` | 通过（无 warning） |
| `cargo test --workspace --locked` | 通过：197 个测试（`metis-agent` 48 = 22 + 1 + 8 + 3 + 14；`metis-core` 58 = 55 + 3；`metis-desktop` 91 = 76 单测 + 15 E2E）；Doc-tests 0 |
| `cargo build --release -p metis-desktop --locked` | 通过；产物 `target/release/metis.exe`，20,469,248 字节（约 19.52 MiB） |

### 3.2 桌面 E2E 测试（`apps/metis-desktop/tests/phase2_e2e.rs`，15 个）

所有用例使用本地回环 `MockModelServer`（OpenAI SSE）与 `MockMcpServer`，临时 `AppPaths::from_home(tempdir)` 与 `MemoryCredentialStore`；不访问外网，不使用真实密钥。测试中的密钥哨兵值仅存在于进程内存与本地回环请求。

| # | 测试 | 实测要点（含服务端计数） |
| --- | --- | --- |
| 1 | `model_config_chat_persists_and_restart_restores_history_draft_and_followup` | 保存模型设置后 `config.toml` 不含明文 key、包含 `metis/model/api_key`，凭据存储保存 key；提问后模型请求 1 次，SQLite 持久化 2 条消息；保存草稿与滚动位置后丢弃并重开后端，恢复活跃会话、2 条消息、草稿与滚动位置；追问后总消息 4 条、请求 2 次，第二次请求包含第一轮 user/assistant 历史，草稿清空 |
| 2 | `new_and_resume_sessions_use_sqlite_without_model_requests` | `/new` 创建空会话、`/resume` 按关键词在 SQLite 命中并按 id 切换；两轮真实提问共 2 次模型请求，`/new` 与 `/resume` 期间请求计数保持 2，不访问网络 |
| 3 | `concurrent_sessions_stream_independently_without_crosstalk` | 会话 A 慢流式进行中新建会话 B 并提问，B 先完成且消息只含 B 内容；切回 A 完成后只含 A 内容；模型请求 2 次，无串扰 |
| 4 | `busy_queue_supports_edit_delete_and_auto_dispatch_next` | 会话忙时入队两条，编辑第 1 条、删除第 2 条；首轮结束后自动派发编辑后的队首；最终 4 条消息无 `queued-two`，队列清空，模型请求 2 次，第二次请求含首轮回答历史与编辑后文本 |
| 5 | `truncated_run_pauses_queue_and_keeps_partial_content_until_resume` | 首轮响应 `finish_reason=length`：运行 `Failed`、队列暂停、部分回答保留、追加“本轮输出被截断”system 提示、`failure_step`/`failure_reason` 非空、请求计数停在 1；`resume_queue` 后派发并成功，请求 2 次 |
| 6 | `cancel_active_keeps_partial_output_pauses_queue_and_allows_resume` | 慢流式期间入队后取消：活动运行清空、最新运行 `Cancelled`、assistant 保留已生成前缀、追加“已取消本轮”提示、队列暂停且请求计数保持 1；`resume_queue` 后排队项完成，请求 2 次 |
| 7 | `translation_is_isolated_until_explicitly_committed` | 独立翻译请求包含源文本、不含主会话历史哨兵、`tools` 为空；流式 delta 累加与最终译文包含译文内容；提交前 SQLite 消息数不变；`commit_translation` 后消息 +1 且直接打开 SQLite 可读 |
| 8 | `mcp_web_search_attaches_sources_and_disconnect_does_not_break_chat_or_translation` | 保存 token 后 `config.toml` 不含明文 token、含 `metis/mcp/magpie/token`；连接状态 `Connected`、工具数 2、白名单 `web_search`/`web_fetch`、缺失为空；测试连接走刷新成功；模型工具调用 `magpie__web_search` 触发 MCP `web_search` 1 次（Bearer 头正确、参数 `query=rust lang`、`max_results=2`），模型请求工具白名单只含 `magpie__web_search`/`magpie__web_fetch`；工具记录 `Completed` 且 `verifiable=true`，assistant 附带 `https://mock.example/` 来源，事件流出现 `ToolRequested`/`ToolFinished`/`SourcesAttached`；关闭 MCP 后状态离开 `Connected`，普通聊天与翻译仍成功，翻译请求 `tools` 为空 |
| 9 | `model_connection_test_reports_success_and_structured_auth_error` | 成功返回 `ok`、无错误类型；401 返回 `ConnectionErrorKind::Auth`、`http_status=Some(401)`，消息不含 API Key；请求体 `max_tokens=1` |
| 10 | `mcp_connection_test_reports_structured_failure_without_leaking_token` | 错误 token 返回失败且消息含认证失败、不含 token；正确 token 返回 `Connected`、工具数 2、消息不含 token |
| 11 | `startup_recovery_marks_unverified_runs_unknown_tools_and_pauses_queue` | 预置 `Running` 运行、`Dispatched` 工具调用与排队消息后启动：`recovery.unverified_run_ids` 1 项、`unknown_tool_call_ids` 含该工具、`paused_sessions` 含该会话；会话视图最新运行 `Unverified`、工具 `Unknown`、队列暂停、可重试 |
| 12 | `unconfigured_model_rejects_submit_with_clear_error` | 未配置模型提交返回 `SubmitError::ModelNotConfigured`，消息含“模型尚未配置”，不创建会话 |
| 13 | `steer_mid_run_is_injected_into_next_model_request` | 工具执行期间 `steer` 注入调整文本；模型请求 2 次，第二次包含调整文本，会话持久化“已调整当前任务”系统消息 |
| 14 | `failed_run_surfaces_step_reason_and_retry_last_recovers` | HTTP 500 失败后步骤归类为“连接”、原因含 500/上游错误、队列暂停、可重试；`retry_last` 后请求 2 次并成功，最终回答存在 |
| 15 | `clear_history_removes_all_local_data` | `clear_history` 返回会话/消息/草稿汇总非零，快照无会话与当前会话；直接打开 SQLite 会话与消息均为空 |

### 3.3 Agent 新增回归（`crates/metis-agent/tests/phase2_extensions.rs` 与单元测试）

| 测试 | 断言要点 |
| --- | --- |
| `follow_up_restores_durable_history_and_empty_history_clears_previous_context` | 第二轮请求携带第一轮 user/assistant 历史；空历史清空上一轮上下文，不泄漏旧会话 |
| `connection_test_reports_success_auth_missing_and_timeout` | 连接测试分别返回成功、401 鉴权失败、404 缺失与超时分类，且不泄漏 API Key |
| `connection_test_classifies_unreachable_endpoint_as_network` | 不可达地址归类为网络错误 |
| 单元测试 3 项 | `connection::tests`：URL 规范化保留显式 `/chat/completions`；错误消息脱敏 API Key 并截断多行响应；无效配置不发起网络请求 |

### 3.4 凭据单元测试（`apps/metis-desktop/src/credentials.rs`，7 个）

覆盖内存存储往返/覆盖/删除/存在性、非法输入不回显密钥、`Debug` 脱敏、规范 target 名、Windows secret blob UTF-8 编解码与非法输入拒绝、UTF-16 NUL 终止 target 名、Windows 原生存储唯一临时 target 的真实往返（`windows_store_round_trip_uses_unique_target`）。

### 3.5 其他桌面单元测试

- `ui::fields::tests`：字段能力与掩码 UTF-8 字节映射。
- `ui::input::tests`：鼠标字节偏移无边界回退、UTF-16 偏移/代理对、编辑跨 grapheme/换行。
- `state` / `settings` / `platform` / `ui::tests` 等原有测试保持通过。

## 4. Release 隔离冒烟实测

- 命令方式：PowerShell 脚本以临时目录 `%TEMP%\metis-phase2-smoke-<guid>` 为父目录，设置 `METIS_HOME=<父目录>\home`，启动 `target/release/metis.exe`，不触碰真实 `%USERPROFILE%\.metis` 或 `%LOCALAPPDATA%\metis`。
- 实测输出摘要（完整路径已脱敏为 `<TEMP>`）：
  - `alive_after_start=True`，主实例启动 6 秒后仍存活，未崩溃；
  - `home_exists=True`、`workspace_exists=True`、`data_dir_exists=True`、`db_exists=True`、`config_exists=True`：应用自行创建 `<METIS_HOME>\workspace`、`<METIS_HOME>\data\metis.db` 与 `config.toml`；
  - 启动第二个同环境实例：`second_exited=True`、`second_exit_code=0`，stderr 输出“已有实例在运行，已请求其显示窗口。”；`primary_alive_after_second=True`，主实例未被第二个实例影响；
  - 退出主实例：向进程线程投递 `WM_QUIT`（脚本化结束，不是托盘菜单点击），`primary_exited_after_wm_quit=True`、`primary_exit_code=0`，stderr 为空；
  - `leftover_metis_processes=0`，`cleanup_removed=True`：临时目录已删除，无残留进程或文件。
- 说明：本次未通过托盘菜单或“更多 → 退出”触发 `quit_app` 路径；该路径与退出时运行中任务提示、设置与草稿最终保存仍属手工复测项。

## 5. 待实机人工复测清单

| # | 验证项 | 操作步骤 | 期望 | 状态 |
| --- | --- | --- | --- | --- |
| 1 | 真实模型配置与测试连接 | 设置 → 模型，填写真实 Base URL、模型名、API Key，点击“测试连接”再保存 | API Key 掩码显示且不回显；显示真实成功/耗时或结构化错误；保存后输入框右侧显示真实模型名 | 待实测（需真实 API 凭据） |
| 2 | 真实模型流式问答与停止 | 提交中文问题，生成中点击“停止” | 流式显示；停止后保留已生成内容并提示已取消，队列暂停 | 待实测（需真实 API 凭据） |
| 3 | 真实 Magpie MCP 连接与搜索 | 设置 → MCP，填写真实 Endpoint 与 token（如需要），保存/测试连接，再点击欢迎页“联网搜索”或要求搜索 | 状态显示已连接 N 工具；只调用白名单只读工具；回答附真实来源链接；工具步骤可展开 | 待实测（需真实 Magpie 服务） |
| 4 | MCP 断开/未配置降级 | 禁用或断开 MCP 后点击“联网搜索”与普通聊天、翻译 | 搜索入口给出清晰提示与配置入口；聊天与翻译仍可用 | 待实测（可结合真实服务断网复测） |
| 5 | 重启恢复活跃会话/草稿/滚动 | 输入草稿并滚动历史，退出后重开 | 恢复活跃会话、消息、草稿与阅读位置 | 待实测（UI 路径；后端恢复已由 E2E 覆盖） |
| 6 | 中文 IME 与多字段输入 | 在输入框、Base URL、模型名、API Key、MCP 字段、翻译输入中分别使用微软拼音组合、候选确认、Esc 取消 | 无候选误发送、无字段串扰；掩码字段光标与删除正常 | 待实测 |
| 7 | 剪贴板与选区 | 在各文本字段 Ctrl+V、Ctrl+C、Ctrl+A、拖选、Backspace/Delete、左右方向键 | 粘贴/复制/全选/删除行为正确；流式追加不破坏选区 | 待实测 |
| 8 | 设置入口统一 | 分别从“配置模型”、更多菜单“设置”、托盘“快捷键设置”打开设置 | 打开统一设置面板并定位对应页签；快捷键修改生效并提示冲突 | 待实测 |
| 9 | 规则文件与配置落盘 | 保存模型/MCP/快捷键设置后检查 `~/.metis/config.toml` 与 Windows 凭据管理器 | 配置只含 `credential_ref`，凭据管理器存在 `metis/model/api_key`、`metis/mcp/magpie/token`，无明文 key/token | 待实测 |
| 10 | 托盘与正常退出 | 通过托盘菜单或“更多 → 退出”退出；再启动并检查热键注销 | 进程退出、托盘图标消失、热键不再触发、无残留进程 | 待实测（脚本冒烟仅覆盖 `WM_QUIT`） |
| 11 | 清除本地历史二次确认与落盘 | 更多 → 清除本地历史 → 确认；检查 SQLite 与重启后状态 | 确认对话框出现；取消不删除；确认后会话/消息清空且重启后为空 | 待实测（后端清理已由 E2E 覆盖） |
| 12 | 窗口外观、多显示器与焦点恢复 | 多缩放/多屏、拖动缩放、隐藏回到原应用 | 保持 Phase 1A 既有表现 | 沿用 Phase 1A 人工清单 |

## 6. 已知边界与遗留

- **真实模型/真实 MCP 未验证**：本地回环覆盖了请求格式、工具白名单、错误映射与流式事件；真实 OpenAI Compatible 服务差异、真实 Magpie token 鉴权与真实来源 URL 仍需用真实凭据复测。
- **真实 Windows Credential Manager 默认 target 未写入**：E2E 使用内存存储；`WinCredentialStore` 只对唯一临时 target 做过真实读写删往返单测。首次真实保存后建议人工检查凭据管理器与 `config.toml`。
- **UI 交互仅有代码与单元级证据**：GPUI 多字段 IME 组合、鼠标选区、剪贴板、掩码光标、卡片滚动与按钮焦点状态未经实机手工操作验证；Phase 1A 的窗口/托盘/热键人工项仍然有效。
- **历史重建范围**：`history_to_agent_messages` 只恢复非空 user/assistant 文本消息；system 提示（失败、截断、取消、steer 确认）与工具回执行不进入下一轮模型上下文，避免失败提示污染后续请求。
- **失败后的队列恢复策略**：失败/截断/取消会暂停队列；“重试”只重发最后一条用户消息，不会自动解除队列暂停，需用户显式点击“继续队列”才派发排队项。
- **翻译是单轮独立请求**：使用固定系统提示（中文→英文、其他→中文），无主会话历史、无 MCP 工具；译文仅在内存中，只有“加入当前对话”写入 SQLite。真实长文本翻译质量和语言识别需真实模型复测。
- **`Store::clear_history` 的物理不可恢复性**依赖 SQLite `secure_delete` 与 `VACUUM`，在 SSD/快照/备份环境下不能替代操作系统级擦除；本次按现有 store 契约验证逻辑清空与重启后为空。
- **`--demo` 入口保留**：仅作为开发演示开关；默认启动不再展示 Phase 1A 假数据，首启无会话时显示空欢迎页。
- **未修改 `.gitignore`**；未添加未授权目录。新增测试工具副本位于 `apps/metis-desktop/tests/common/mod.rs`，与 `crates/metis-agent/tests/common/mod.rs` 同源，便于桌面端 E2E 独立编译。
