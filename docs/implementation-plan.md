# Metis 演进路线与阶段状态

[返回首页](../README.md)

本文记录 Metis 已完成的里程碑基线与后续重点演进方向，替代早期 Phase 0/1A 探索期草稿。

## 已完成基线

| 阶段 | 核心交付 | 状态 |
| --- | --- | --- |
| 1. 核心底座（`metis-core`） | 三层目录隔离、TOML 配置、本地命令解析、会话/队列/运行态协调器、SQLite + FTS5 存储与崩溃恢复 | 已完成 |
| 2. 安全 Agent 内核（`metis-agent`） | `yoagent 0.28.4` 流式适配、`StopReason::ToolUse` 门禁与截断同步中止、回执防重放、MCP HTTP/SSE 与 stdio 隔离、Windows Job Object、日志脱敏 | 已完成 |
| 3. 桌面端 MVP 与 4 原语工具 | GPUI 窗口、热键/托盘/单实例、Windows Credential Manager、独立翻译卡片、4 内置原语（`read_file`/`write_file`/`edit_file`/`shell`）、`Restricted`/`FullAccess` 双访问模式与审批确认条 | 已完成 |
| 4. 阅读体验与消息交互 | 完整 GFM Markdown（表格、嵌套/任务列表、代码块、引用、安全链接）、CJK 避头尾折行、原地重做（`Regenerate`）、复制/回顶/来源胶囊/悬浮时间戳 | 已完成 |
| 5. 记忆与技能 MVP（Memory & Skills） | `SOUL.md` / `MEMORY.md` / `memory/<topic>.md` / `journal/`、宿主防泄密/防误删与撤销历史、标准 `SKILL.md` 多目录发现（含 `~/.agents/skills` 与 `~/.metis/skills`）、Prompt 渐进注入、`/` 技能补全与「记忆与技能」设置页 | 已完成 |
| 6. G5 品牌与双主题重塑 | Metis G5 银白陶瓷/黑曜石图标全量嵌入、任务栏显示修复、Obsidian & Ceramic 双主题体系、统一 `UiIcon` 矢量图标与分组设置页 | 已完成 |
| 7. 模型设置 | 窗口内设置页、当前模型切换、服务商预设与详情、模型添加浮层、草稿保护和独立连接测试 | 已完成 |

## 下一阶段候选重点（按极简克制原则按需推进）

1. **技能生态便捷管理**：支持 `skills-lock.json` 展示、快捷导入/同步本地或 Git 技能仓库，同时保持零黑盒、纯文件可见。
2. **显式上下文附加**：按需支持在发送前显式附加本地文件、剪贴板片段或截图（发送前可见、可移除，绝不隐式读取屏幕或无关内容）。
3. **跨平台补齐**：在保持 Windows 一等体验的前提下，逐步补齐 macOS / Linux 的平台层适配（热键、托盘、凭据存储与路径打开）。
4. **长期会话治理**：评估超长对话的手动 `/compact` 摘要压缩与月度记忆日志沉淀机制，保持 Token 效率与历史可读性。
