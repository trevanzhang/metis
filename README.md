# neogent

按下 `Alt + Shift + X`，接着上一次对话，随时提问、翻译、搜索，或者委托一个需要调用工具的任务。

**2026-12-30 已定案**　项目由 neoXBar 更名为 **neogent**，Agent 内核采用 **yoagent**。后续工作目录为 `D:\TrevanCode\neogent`。当前处于产品设计与技术验证阶段，尚无正式桌面应用。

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

- NeoPad 的 `Alt + X` 用来记录。neogent 的 `Alt + Shift + X` 用来交代任务。两者可以独立使用。
- 默认沿用当前对话。只有用户明确执行 `/new` 才新建。用 `/resume` 回到历史对话。
- 原生 Rust 路线，界面倾向 GPUI，工具通过 MCP 接入 Magpie 等服务。快速问答、翻译、搜索属于基础能力。
- 实验固定 `yoagent 0.28.4`。已验证本机模拟模型和 stdio MCP，真实模型、Magpie、GPUI 及应用端到端体验仍待验证。
- 最近一次关键发现是长度截断时可能执行已生成的完整工具参数。接入有副作用的工具前，先复测停止原因和权限拦截。

`research/` 是历史实验快照。旧名称和曾推荐 Pi Core 的文字保留在原始资料中，当前选型以本页和技术决策文档为准。根目录没有产品 Cargo 工程，实验程序也不承担产品入口的职责。
