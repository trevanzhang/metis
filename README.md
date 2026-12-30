# Metis

按下 `Alt + Shift + X`，接着上一次对话，随时提问、翻译、搜索，或者委托一个需要调用工具的任务。

**2026-12-30 已定案**　项目由 neoXBar / neogent 正式定名为 **Metis**（墨提斯 / Μῆτις，寓意实践智慧与灵活应变），Agent 内核采用 **yoagent**。当前处于 Phase 0 / 1A / 1B 完成并准备进入 Phase 2 合流阶段。

## 从这里继续

| 想了解什么 | 阅读入口 |
| --- | --- |
| 首版窗口怎样设计、按什么顺序实施、每阶段怎样验收 | [Windows 首版实施计划](docs/implementation-plan.md) |
| 哪些需求已确定，哪些仍待讨论 | [产品与交互](docs/product.md) |
| 为什么选 yoagent，应用与框架如何分工 | [技术决策与风险](docs/architecture.md) |
| 下一步怎样验证，什么结果才算通过 | [下一阶段验证清单](docs/validation.md) |
| Pi、Orca、Rust 生态调研，性能数据和复现方式 | [研究索引](research/README.md) |
| 查看 yoagent 实验代码、边界用例和原始事件 | [Rust 测试程序](research/yoagent/main.rs) · [边界用例](research/yoagent/edge.mjs) · [实测记录](research/yoagent/checked.ndjson) |

## 当前基线

- NeoPad 的 `Alt + X` 用来记录。Metis 的 `Alt + Shift + X` 用来交代任务。两者可以独立使用。
- 默认沿用当前对话。只有用户明确执行 `/new` 才新建。用 `/resume` 回到历史对话。
- 原生 Rust 路线，界面采用 GPUI（`0.2.2`），工具通过 MCP 接入 Magpie 等服务。快速问答、翻译、搜索属于基础能力。
- 内核锁定 `yoagent 0.28.4`。本地三层目录：`~/.metis/`（配置）、`~/.metis/workspace/`（Agent 默认工作目录）、`%LOCALAPPDATA%\metis\`（运行态数据库与日志），支持 `METIS_HOME` 覆盖。
- 关键安全边界：长度截断时不仅拒绝工具执行，还须同步中止当前循环，防止把拒绝文本喂回模型诱发重试。

`research/` 为本地历史实验快照（已在 `.gitignore` 中忽略，不纳入仓库版本管理）。当前选型与设计以本页及 `docs/` 下文档为准。
