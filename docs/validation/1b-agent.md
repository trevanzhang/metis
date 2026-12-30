# Phase 1B 验证记录：Agent 适配层、执行前拦截与 MCP

- 日期：2026-12-30
- 阶段：Phase 1B（`crates/neogent-agent`，`yoagent = "=0.28.4"` 精确锁定）
- 环境：Windows 11 Pro 10.0.26300，Rust 1.96.0，Cargo workspace edition 2024
- 范围：OpenAI Compatible 适配层、执行前安全门禁、MCP HTTP/stdio 传输与白名单、搜索适配器、可计数模拟回归、命令行探针
- 结论：**本地模拟证据全部通过；真实模型、真实 Magpie/MCP、完整桌面联合尚未实测，不记为通过。**

## 1. 证据分层与总览

| 证据层 | 状态 | 说明 |
| --- | --- | --- |
| 本地模拟（回环模型 + 回环 MCP + stdio 测试替身） | 通过 | 42 个测试：19 单元测试 + 14 安全回归 + 8 MCP 隔离 + 1 日志脱敏；服务端请求/工具调用计数均为精确断言 |
| 真实模型（OpenAI Compatible） | 未测 | `probe --mode model` 需 `NEOGENT_PROBE_BASE_URL` / `NEOGENT_PROBE_MODEL` / `NEOGENT_PROBE_API_KEY`；缺凭据时明确输出“未测”并以退出码 2 结束 |
| 真实 Magpie / MCP | 未测 | `probe --mode mcp` 需 `NEOGENT_PROBE_MCP_URL`（可选 token）；仅用本地 HTTP JSON/SSE 与 stdio 替身验证了协议路径，未连接真实 Magpie |
| 真实模型 + 真实 MCP 联合 | 未测 | `probe --mode full` 同时需要上述两组变量；本地模拟联合链路通过，真实“检索 → 读取 → 带链接回答 → 追问”仍待凭据 |
| 完整桌面应用 | 未测 | 不属于本 worker 范围（`apps/neogent-desktop` 禁止修改）；本层仅提供 `run_turn` / `steer` / `cancel` 与 `AppEvent` 接口 |

真实模式缺少凭据时的实际输出（退出码均为 2，不记为通过）：

```text
[未测] mode=model 缺少环境变量：NEOGENT_PROBE_BASE_URL, NEOGENT_PROBE_MODEL, NEOGENT_PROBE_API_KEY；未执行真实请求，不记为通过。
[未测] mode=mcp 缺少环境变量：NEOGENT_PROBE_MCP_URL；未执行真实请求，不记为通过。
[未测] mode=full 缺少环境变量：NEOGENT_PROBE_BASE_URL, NEOGENT_PROBE_MODEL, NEOGENT_PROBE_API_KEY, NEOGENT_PROBE_MCP_URL；未执行真实请求，不记为通过。
```

## 2. 必测输入表（§5.3 五类安全拦截）

所有场景均为自给自足的纯 Rust 测试：`tests/common/mod.rs` 提供可计数的 OpenAI SSE 替身与 MCP HTTP 替身；不依赖 `research/`、Node 或 Python。每个场景都断言模型服务端请求次数与 MCP 服务端工具调用次数。

| 必测输入 | 测试 | 服务端计数实测 | 应用端结果实测 |
| --- | --- | --- | --- |
| 正常结束、参数完整、已授权 | `normal_tool_call_executes_once_and_receipt_matches_id` | 模型请求 2 次；MCP `web_search` 调用 1 次；模型请求 `tools` 仅含 `magpie__web_search`、`magpie__web_fetch`；模型请求携带 `Bearer` 模型密钥；未配置 MCP 凭据时不发送 `Authorization` | 工具回执 `call_ok_1` 为 `Completed` 且 `verifiable = true`；`ToolRequested` / `ToolFinished` 使用同一 ID；产生 2 条 `SourcesAttached`；`ToolRequested.redacted_args` 不含查询原文；最终状态 `Succeeded` |
| `finish_reason=length`（含完整 `{}` 参数） | `length_truncation_with_complete_empty_object_executes_zero_and_stops_loop`、`length_truncation_with_valid_complete_arguments_still_denies` | 两种参数形态下：MCP 工具调用均为 **0** 次；模型请求总数均为 **1** 次（未续发下一轮） | 状态 `Failed`、`truncated = true`；发出 `RunTruncated`（原因含 `length`/截断）；回执为 `Denied` 且带具体截断原因；`ToolFinished` 为 `Denied` |
| 无效参数 / 未知停止原因 / 用户拒绝 / 派发前取消 | `invalid_arguments_schema_violation_executes_zero_with_specific_reason`、`malformed_json_arguments_execute_zero_and_report_failure`、`non_tool_use_stop_reason_denies_tool_and_stops_followup_request`、`approval_not_granted_denies_tool_with_zero_calls`、`cancel_before_dispatch_denies_tool_with_zero_calls` | 全部被拦截项 MCP 调用 **0** 次：schema 缺 `query` → 0；残缺 JSON→ 0；`content_filter`/`Refusal` 带工具调用 → 0 且模型请求仅 1 次；`RequireApproval` 未获批准 → 0；策略放行前被 `cancel()` 取消 → 0 且模型请求仅 1 次 | schema 拒绝原因含 `invalid arguments` 与字段 `query`；残缺 JSON 给出解析失败原因；`content_filter` 产生 `RunTruncated`（含 `refusal`）且状态 `Failed`；批准路径回执 `Denied`（原因含“需要用户批准”/approval）；派发前取消回执 `Denied`（原因含“取消”）、状态 `Cancelled`；无虚假成功 |
| 同轮两个独立只读调用，一项获准一项拒绝 | `same_round_two_calls_one_allowed_one_denied_keep_independent_receipts` | 同轮 `call_allowed`（`web_search`）调用 **1** 次；`call_denied`（`web_fetch` 缺 `url`）调用 **0** 次；模型请求 2 次 | 两个调用各自保留独立回执：`call_allowed` = `Completed`/可核验，`call_denied` = `Denied`/可核验（原因含 `invalid arguments` 与 `url`）；`ToolFinished` 分别记录两种状态，拒绝项未随其他项放行 |
| 已执行后丢回执或取消 | `lost_response_marks_unknown_and_reconnect_never_replays_same_id`、`cancel_after_dispatch_marks_unknown_once_without_replay` | 断连场景：MCP 服务端实际执行 1 次；断开重连后同轮/下一轮用相同 `tool_call_id` 重放，服务端仍仅 1 次（无新增）；取消在途场景：慢工具（600 ms）服务端收到 1 次，模型请求仅 1 次 | 断连回执 `call_drop` = `Unknown`、`verifiable = false`、保留原 ID 与原因（`connection lost` / `result unknown`）；重连后再次收到同 ID 仍为 `Unknown` 且错误未变，不重放；在途取消回执 `call_inflight` = `Unknown`、`verifiable = false`，取消在 2 秒内返回，状态 `Cancelled` |

补充的单元级门禁验证（`src/` 内）：

- `adapter::tests::snapshot_uses_latest_assistant_not_last_message`：同轮多工具时最后一条消息可能是工具结果；门禁按 `tool_call_id` 定位最新 `Message::Assistant` 快照，不依赖 `c.messages.last()` 是 Assistant。
- `adapter::tests::snapshot_reports_length_and_non_tooluse_stop_reasons`：快照校验 `StopReason::Length` 与 `StopReason::ToolUse` 等非 `ToolUse` 情况。
- `policy::tests::stop_reason_must_be_tool_use`、`schema_validation_rejects_missing_or_wrong_types_without_echoing_args`、`builtin_shell_names_are_hard_denied_even_if_added`、`mutation_and_outside_workspace_scopes_are_denied`、`default_policy_allows_only_magpie_search_tools`。
- `search::tests::disconnected_provider_reports_explicit_degradation`：未连接搜索服务时返回 `Unavailable`，明确提示“未连接搜索服务”，且提示不含查询正文。

## 3. 额外回归

| 回归项 | 测试 | 实测结果 |
| --- | --- | --- |
| 白名单外工具绝不出现在模型请求 payload | `unlisted_tools_never_appear_in_model_request_payload` | 模型请求中的工具名集合精确等于 `{magpie__web_fetch, magpie__web_search}`；静态注册但未授权的 `local_secret`、`bash`，以及 MCP 目录中的 `hidden_admin`、`list_files`、`find`、`grep` 均未出现；静态工具执行计数为 0 |
| 运行中 `steer` 生效 | `steer_mid_run_is_injected_into_next_model_request` | 工具执行期间调用 `adapter.steer("请改为更简洁的回答")`；模型请求总数为 2，第二次请求的 `messages` 包含该调整文本；运行结束后再次 `steer` 返回 `AdapterError::NoActiveRun` |
| 独立快问 / 翻译不携带 MCP 初始化阻塞 | `quick_prompt_does_not_wait_for_mcp_initialization` | 后台对回环 MCP 发起 `connect`，服务端对所有请求注入 5 s 延迟（客户端超时 3 s）；在此期间独立问答在 1.5 s 超时保护内完成，模型请求 1 次、payload 工具列表为空、MCP `tools/call` 0 次；证明 `ToolSource::tools()` 只读本地筛选缓存，且 `connect` 网络握手不持有状态锁 |
| `tracing` 日志不泄漏敏感信息 | `tracing_output_redacts_credentials_queries_and_arguments` | 捕获 TRACE 级全部输出，断言不含模型 API Key、`Bearer sk-`、MCP token、查询哨兵文本、未脱敏工具参数哨兵、用户提示哨兵及 `Authorization` 头；同时确认运行日志已实际被捕获（非空） |

## 4. MCP 隔离、凭据与 stdio 生命周期（`tests/mcp_isolation.rs`）

| 测试 | 断言要点 |
| --- | --- |
| `discovery_filters_unlisted_tools_and_blocking_direct_calls` | 默认目录 6 个工具，`advertised_count = 6`；仅 `web_search` / `web_fetch` 进入目录与授权；对 `hidden_admin` / `bash` / `list_files` / `echo` 直接调用 `call_authorized_tool` 返回 `NotAuthorized` 且 MCP `tools/call` 计数为 0 |
| `refresh_detects_renamed_or_removed_whitelist_tool_and_revokes_it` | 远端将 `web_fetch` 改名/下线后 `refresh` 返回 `Degraded`，原因含 `web_fetch` 与“改名或下线”提示，`missing_whitelist = ["web_fetch"]`，旧工具立即不可授权且调用返回 `NotAuthorized`、无网络派发；目录恢复后重新 `Connected` |
| `switching_servers_clears_cache_and_scopes_credentials` | 服务 A（token-alpha）切到服务 B（token-beta）后 generation 递增；A 仅额外收到一次带旧 token 的会话关闭 `DELETE`，无工具/目录请求；B 的所有请求只带 `Bearer token-beta`；切换到缺少正确 token 的服务 C 返回 `AuthFailed`，状态 `Degraded`，旧目录与授权清空，C 未收到任何 `Authorization` |
| `cross_origin_redirect_never_forwards_credentials` | A 返回指向 B（不同端口，跨域）的 302；连接失败并降级；B 收到 0 次请求，凭据仅发往配置的 A，未跨域透传 |
| `http_mcp_supports_sse_responses_and_session_header` | POST 响应为 `text/event-stream` 时完成初始化、目录发现与搜索调用；`Accept` 含 JSON 与 SSE；会话标识头在 SSE 响应中保留；工具调用 1 次并返回文本结果 |
| `connect_timeout_and_failure_window_layout_are_reported_as_degraded` | 服务端 900 ms 延迟、客户端 120 ms 超时：连接快速失败（< 600 ms），错误含“超时”，状态 `Degraded`、允许工具为空、缺失白名单列出两项、不再可调用；HTTP 503 同样降级 |
| `stdio_fixture_sanitizes_env_filters_catalog_and_dies_on_disconnect_or_drop` | 启动 `neogent-mcp-stdio-fixture`：目录含 4 个工具但仅 3 个白名单工具进入目录，`hidden_admin` 调用返回 `NotAuthorized`；`env_probe` 结果包含显式配置变量与显式允许继承的变量，**不含**模型 `OPENAI_API_KEY`、敏感 token 变量及未允许变量；子进程 PID 在 `disconnect()` 后退出（Windows Job Object），进程句柄/服务 `Drop` 后同样退出 |
| 单元测试 `mcp::job_tests::{job_object_kills_child_when_transport_is_dropped, close_kills_child_and_job_release_is_idempotent, env_sanitizer_drops_model_api_keys}` | 使用 `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` 绑定 `ping.exe -n 30 127.0.0.1`：关闭 Job 句柄 / `close()` 后子进程退出，重复关闭幂等；环境变量清洗丢弃模型 API Key |

搜索适配器实测（`search_provider_reports_disconnected_and_connected_behaviour`）：未连接时返回 `SearchError::Unavailable` 且不泄漏查询；连接后 `McpSearchProvider` 返回 2 条 `SearchResultItem`，URL/摘要/source 正确，服务端 `web_search` 调用 1 次；预取消返回 `Cancelled` 且不派发；不派发前超时映射 `Timeout`（已派发后超时服务端仍只记录 1 次调用且不重放）；会话中途 401 映射 `AuthFailed`；断开后再次搜索恢复明确 `Unavailable`。

## 5. 探针与实测输出

### 5.1 `probe --mode mock`（离线回环，本地实测）

命令：

```text
cargo run -p neogent-agent --example probe -- --mode mock
```

实际输出（单次样本，仅作阶段拆解，不据此下尾延迟结论）：

```text
probe mode: mock (offline loopback mock servers)
阶段耗时(进程启动/客户端构造): 2.54 ms (客户端构造 0.21 ms)
阶段耗时:
  首连 (MCP initialize + 首次目录): 4.31 ms
  工具发现 (tools/list 刷新): 1.02 ms
  首字 (首个流式增量): 1.84 ms
  工具执行 (ToolRequested -> ToolFinished): 0.80 ms
  整轮 (run_turn): 22.92 ms
断言: model_requests=2 (期望 2), tool_calls=1 (期望 1), receipt=Completed/verifiable, status=Succeeded, allowed_tools=[web_search,web_fetch]
结果: PASS
```

说明：`mock` 使用分片流式响应（文本 4 字符分片、工具参数 7 字符分片）驱动完整两轮模型请求与一次授权 `web_search` 调用；断言模型请求恰好 2 次、MCP 工具调用恰好 1 次、回执 `Completed` 且可核验、状态 `Succeeded`。耗时随进程调度波动，属本地单样本原始值。

### 5.2 真实模式入口（待提供凭据后实测）

```text
cargo run -p neogent-agent --example probe -- --mode model
cargo run -p neogent-agent --example probe -- --mode mcp
cargo run -p neogent-agent --example probe -- --mode full
```

环境变量：

- 模型：`NEOGENT_PROBE_BASE_URL`、`NEOGENT_PROBE_MODEL`、`NEOGENT_PROBE_API_KEY`
- MCP：`NEOGENT_PROBE_MCP_URL`，可选 `NEOGENT_PROBE_MCP_TOKEN`、`NEOGENT_PROBE_MCP_SERVER`（默认 `magpie`）、`NEOGENT_PROBE_MCP_TOOL`（默认 `web_search`）
- 通用可选：`NEOGENT_PROBE_TIMEOUT_MS`、`NEOGENT_PROBE_QUERY`、`NEOGENT_PROBE_PROMPT`

尚未实测项（待提供凭据）：

- `model`：真实 OpenAI Compatible 多轮流式、分片参数、取消、超时、限流/鉴权错误；记录首字与整轮时间。
- `mcp`：真实 Magpie/MCP `initialize`、会话标识回传、分页/目录发现、`tools/list` 筛选、一次 `web_search`、`web_fetch` 公开页面、关闭与重连、普通 JSON 与 POST SSE 响应、过期会话、401/403 与停滞。
- `full`：公开题材“检索 → 读取原文 → 附链接回答 → 追问”，人工打开链接核对，断开服务后翻译，取消后恢复普通问答，重连不重放旧调用。
- 冷启动与首次延迟（B5）：真实 Release 进程冷启动、安全扫描/DLL 加载、`Agent`/HTTP 客户端构造、系统代理解析、首次网络连接与首个流式事件的拆分；本记录仅提供本地回环模拟拆解。

## 6. 关键实现说明

- **执行前门禁**：`ExtensionMode::Required` + `RunHooks::before_tool`。门禁在派发前完成取消检查、工具身份解析、最新 Assistant 快照 `stop_reason == StopReason::ToolUse` 校验、白名单/硬拒绝名单、参数对象与大小、JSON Schema 子集校验、`TargetScope` 校验；任何一步失败返回 `ToolDecision::Deny` 并写入 `Denied` 回执。
- **截断同步终止**：`RunHooks::on_event` 在观察者转发前同步看到 `MessageEnd`；发现 Assistant `stop_reason = Length` 或含工具调用的非 `ToolUse` 停止原因时，记录截断原因并同步取消本轮 `run.cancel` 令牌（等效循环终止，`execute_tool_calls` 与下一轮模型请求都不会发生），同时 `before_tool` 仍二次拒绝；`RunTruncated` 事件与 `Denied` 回执均由事件映射层补齐。用户取消路径在 `run_turn` 中触发 `agent.abort()` 并排空事件后结束。
- **回执与防重放**：`ReceiptTracker` 严格状态机；派发前 `ensure_not_dispatched` 拒绝重复 ID，包装工具在真正执行前 `claim_dispatch`，执行后 `complete` / `mark_failed`，派发后取消/超时/断连标记 `Unknown`（`verifiable = false`）并保留原 `tool_call_id`；终态不可被后续同名事件覆盖，重连不重放。
- **MCP 目录与凭据**：先 `tools/list` 再按策略过滤，未授权工具不注册、不出现在模型 payload；`connect` 切换先清空旧连接/缓存/授权并在网络握手前释放状态锁；HTTP 凭据只附着于对应配置服务的 `HttpTransport`，沿用 yoagent 默认同源重定向策略，跨域重定向不跟随，测试确认目标服务 0 请求；stdout/stderr 处理不记录子进程原始输出。
- **stdio 与 Windows Job Object**：`JobStdioTransport` 使用 `env_clear()` + 最小继承白名单（另排除所有模型 API Key 变量名与敏感名）+ 显式配置环境；Windows 下 `CreateJobObjectW` + `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` + `AssignProcessToJobObject`，`close()`/`Drop` 释放 Job 句柄终止子进程树。

## 7. `yoagent 0.28.4` 限制与是否引入 `rmcp` 的评估

已确认的限制/行为（均有对应测试覆盖或规避）：

1. **仅返回 `ToolDecision::Deny` 不能停止循环**：仍会产生 `ToolExecutionStart/End` 并把拒绝文本喂回模型，可能引发下一轮请求。本实现通过 `on_event` 同步取消本轮令牌，测试中 `length`/`content_filter` 场景模型请求总数严格为 1。
2. **`unparsed_tool_arguments` 与 `Refusal` 路径不经过 `before_tool`**：参数 JSON 无法解析时 yoagent 在 middleware/扩展前直接生成错误工具结果；`Refusal` 路径直接对工具调用生成未执行结果并结束。本实现由事件映射层为这些调用补齐 `Denied` 回执与 `ToolFinished`，且不派发任何工具；`Refusal` 不续发模型请求。
3. **同轮多工具时消息列表末尾可能是工具结果**：`before_tool` 必须按 `tool_call_id` 在历史中定位最新 Assistant 快照校验 `StopReason`，不能假设 `C.messages.last()` 为 Assistant；已用单元测试固定。
4. **MCP 便利注册方法会暴露全部目录**：未使用 `McpToolAdapter::from_client` 等便利入口，改为显式 `tools/list` + 策略筛选后自行注册 `AgentTool` 与 `ToolSource`。
5. **内置 MCP HTTP 传输能力边界**：支持 POST JSON、POST 返回 SSE 帧、`Mcp-Session-Id` 会话回传与关闭时 `DELETE`、默认仅同源重定向；不包含服务端主动 GET SSE 推送、断点续收、双向服务端请求、OAuth 刷新等。真实 Magpie 搜索/读取所需能力尚未实测。
6. **stdio 传输**：yoagent 侧没有满足本任务 Windows Job Object + 环境隔离要求的默认 stdio 实现，本包基于 `McpTransport` trait 提供 `JobStdioTransport`，没有同时引入第二套 MCP 客户端。

**选型结论**：当前保留 yoagent 内置 `HttpTransport` + `McpClient` 与本包 `JobStdioTransport`，**未引入 `rmcp`**；没有发现本地用例需要 rmcp 的信号。出现以下任一真实实测信号时，应按 §5.2 说明用 rmcp 重跑同一套用例后再决定：真实 Magpie 依赖服务端 GET SSE 推送/断点续收/双向请求，或真实鉴权（OAuth/动态 token）、重连、SSE 解析在本实现下失败。真实模型与 Magpie 凭据目前未提供，因此真实联合验收保持待办。

## 8. 本次验证命令与结果

执行并通过：

```text
cargo fmt --all -- --check
cargo check -p neogent-agent --all-targets
cargo test -p neogent-agent
cargo clippy -p neogent-agent --all-targets -- -D warnings
cargo run -p neogent-agent --example probe -- --mode mock
```

测试汇总（本地模拟）：

```text
unittests src/lib.rs:           19 passed
tests/log_redaction.rs:          1 passed
tests/mcp_isolation.rs:          8 passed
tests/safety_regression.rs:     14 passed
doc-tests:                       0
合计:                           42 passed, 0 failed
```

未能验证项：真实模型请求、真实 Magpie/MCP 连接与工具调用、真实联合检索回答、Windows 正式冷启动与系统代理解析延迟、完整桌面应用集成——均标为“未测”或“待提供凭据后实测”，未计入通过。
