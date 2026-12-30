# 系统架构与技术决策 01 · 采用 yoagent

[返回首页](../README.md) · 2026-12-30 · 本文记录内核选型（ADR-01）与当前生效分层架构，后续重大选型结论按 ADR 形式追加

## 决策及依据

metis 采用原生 Rust Agent 路线，复用 [yoagent](https://github.com/yologdev/yoagent/tree/v0.28.4)。实测基线为 0.28.4（MIT）。后续升级应对照本地用例复测。版本基线不代表永久锁定某个补丁版本。

选型的关键约束来自交互。一个窗口要能延续主会话，在其他任务执行时仍可及时处理独立请求，还要允许用户选择何时排队、何时调整当前任务。yoagent 已提供多轮推理、流式事件、工具钩子、MCP、消息序列化及可并存的 Agent 实例，能在 Windows Rust 程序中直接使用。由宿主管理产品状态，可避免为每个会话启动独立的完整 CLI。

Pi 的执行循环、上下文管理和事件设计仍值得借鉴。早期的 Pi Core + Node 子进程方案已被本次决定取代。无需为产品安装 Node 或 Python。当前实验使用 Node 驱动模拟模型和 MCP；第三方 MCP 服务可能自带运行环境要求。Rust 依赖链仍含 `aws-lc-sys` 等原生组件。

## 推荐的职责划分

| 层 | 负责的内容 | 待验证的选择 |
| --- | --- | --- |
| 窗口与系统集成 | 热键、焦点、中文输入、显式输入材料（后续扩展选区与附件）、消息渲染与工具卡片、UI 与 Tokio 异步桥接 | GPUI、gpui-component、Windows API |
| 应用层 | 活跃会话、运行任务、普通排队托管、草稿、历史检索、目录与沙箱边界、撤销授权 | Tokio、SQLite、FTS5 中文检索、系统凭据存储 |
| Agent 适配层 | 绑定会话与运行实例，转换事件，处理停止原因（含截断中止）和工具请求，对接运行中 `steer` | yoagent 执行循环、Provider、RunHooks、上下文管理 |
| 工具层 | 发现能力、白名单筛选、验证参数、检查授权、执行、核对回执与子进程生命周期管理 | 内置 MCP 客户端与 rmcp 对照、Magpie、Windows 原生工具 |

应用内部按 `session_id`、`run_id` 和 `tool_call_id` 关联消息与事件。界面只订阅状态，隐藏窗口不会销毁运行实例。普通会话按需重建，保留正在执行和等待批准的实例。会话数量无需等于常驻 Agent 数量。

## 请求与会话

- **快速问答、翻译**。可直接向已配置模型请求。无需先分类，也无需等待日历或其他无关 MCP 服务。明确的独立操作只发送选定材料。
- **联网搜索**。接入可用的搜索与网页读取工具，保存原始链接及必要的来源信息。Pi 的 `tool_search` 表示发现工具，与互联网搜索用途不同。
- **多步执行**。按任务提供工具，允许读操作并行。可能冲突的写操作按资源协调。任务状态区分运行中、等待确认、成功、失败、取消和结果待核实。
- **命令与队列**。`/new` 和 `/resume` 由宿主本地解析。恢复已有任务时优先重新订阅，避免重复派发。忙时按 `Enter` 的普通排队由应用层统一托管（支持编辑、删除与失败暂停），待本轮收到终态事件后再由应用层逐条派发，不提前灌入框架内部队列；用户主动按 `Ctrl + Enter` 调整当前任务时，再通过 `yoagent` 的 `steer` 在执行边界插入指令。两者均不能撤销外部已发生的动作。
- **长会话**。用户完整记录、发给模型的有效上下文、压缩摘要和长期记忆分开。保存格式记录版本及 Provider 专有字段。历史可读和运行可恢复是两项验收。新进程能读出对话记录，不保证它能安全重放中断中的操作。

## 工具执行的三个关键边界

1. **停止原因先于执行（拦截须同步中止循环）**。在 OpenAI Compatible 模拟响应中，完整 `{}` 参数配合 `finish_reason=length` 仍触发了调用。实验使用 `ExtensionMode::Required` 和 `before_tool` 检查 `StopReason::ToolUse`，截断调用降至零（见 [实验 Gate](../research/yoagent/main.rs) 和 [结果](../research/yoagent/checked.ndjson)）。但原始日志 `guardcut` 同时暴露出：仅返回 `ToolDecision::Deny` 仍会触发 `ToolExecutionStart` 并把拒绝文本回传模型发起下一轮请求。因此生产策略必须做到两点：一是按本轮助手消息快照（而非简单假设 `c.messages.last()` 始终是助手消息，避免同轮多工具时被前一个工具结果覆盖）校验所有支持协议的停止原因；二是检测到 `length` 截断或非法结束时，拒绝执行并同步 `abort()` 中止当前循环，防止模型自动重试或编造完成文案。
2. **访问模式、授权与目录沙箱**。来自网页、文件、剪贴板和服务端的内容按外部不可信资料对待。内置 4 原语（复用 `yoagent` 原生跨平台 `read_file` / `write_file` / `edit_file` + 跨平台宿主 `shell`）由双访问模式（`AccessMode::{Restricted, FullAccess}`）管控：`Restricted`（默认）在 `~/.metis/workspace/` 沙箱内及常规只读探测中默认放行，仅在跳出沙箱工作区写入或执行越界/系统变更时暂停等待审批（等待审批期间不计入整轮运行超时）；`FullAccess` 直接放行本机工具调用。无论哪种模式，本地数据三层隔离硬红线保持生效：`~/.metis/` 根配置与 `%LOCALAPPDATA%\metis\` 运行态数据库默认禁止 Agent 写入或直访，密钥与令牌仅存 Windows Credential Manager。对发信、覆盖、删除等外部副作用显示实际对象和影响范围。超时后先查询结果，再决定是否重试。工具事件或模型的完成文案无法单独证明外部操作成功。
3. **Windows 工具链与子进程生命周期**。0.28.4 的 [bash](https://github.com/yologdev/yoagent/blob/v0.28.4/src/tools/bash.rs) 和 [list_files](https://github.com/yologdev/yoagent/blob/v0.28.4/src/tools/list.rs) 使用 `bash` 和 `find`，搜索依赖外部命令。建议先只注册需要的能力，文件操作采用 Rust 原生接口并限定工作区边界，命令执行再按需要接入 PowerShell。运行外部 stdio MCP 时控制传入的环境变量（避免把模型凭据交给无关子进程），并通过 Windows Job Object（`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`）绑定子进程生命周期，防止主进程异常退出后遗留孤儿进程。

## 可借鉴的上游

- [yoagent 消息与队列](https://github.com/yologdev/yoagent/blob/v0.28.4/src/agent.rs)、[会话树](https://github.com/yologdev/yoagent/blob/v0.28.4/src/session.rs)、[扩展与钩子](https://github.com/yologdev/yoagent/blob/v0.28.4/src/extension.rs)。
- [官方 Rust MCP SDK](https://github.com/modelcontextprotocol/rust-sdk) 适合对照验证 HTTP 鉴权、连接生命周期和工具共享。是否引入第二套客户端仍待决定。
- [Goose 状态机](https://github.com/aaif-goose/goose/tree/main/crates/oi-kit-agent) 和 [ADK-Rust](https://github.com/zavora-ai/adk-rust) 的审批、持久化与恢复适合作为复杂任务的设计参考。
