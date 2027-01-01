# Metis 验证门禁与验收清单

[返回首页](../README.md)

## 1. 自动化验证门禁（每次合入必跑）

在仓库根目录执行（Windows PowerShell 5.1）：

```powershell
cargo fmt --all -- --check
cargo check --workspace --all-targets --locked
cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo build --release -p metis-desktop --locked
```

### 当前自动测试覆盖面（341+ 项测试）

- **`metis-core`**：三层路径与硬保护分类、TOML 配置、本地命令防误触发、SQLite 迁移/FTS5/恢复/重做截断、标准 `SKILL.md` 多目录发现与覆盖、分层记忆解析/密钥检测/防误删/撤销栈。
- **`metis-agent`**：`StopReason::ToolUse` 与 `finish_reason=length` 同步中止、回执防重放、MCP 白名单/凭据隔离/跨域重定向/Job Object 子进程回收、4 原语审批流与超时暂停、记忆与技能权限矩阵与脱敏/防误删拦截、日志脱敏。
- **`metis-desktop`**：GFM Markdown 解析与 CJK 避头尾断行、G5 双主题解析与矢量图标状态、回环 E2E（模型配置与续聊、排队与 `steer`、独立翻译、MCP 联网来源、原地重做、记忆与技能多目录发现及动态 Prompt 刷新）；主编辑框图片粘贴/缩略图/多模态发送（真实 `image_url` data URL、仅图消息、非连续编号与恢复、原子插入锚点与 FIFO 粘贴队列、忙碌会话拒绝并保留草稿、已知/未知视觉能力与明确 provider 拒绝记忆、通用 400 不误判）。

### 探针工具（可选独立实测）

```powershell
# 本地 mock 全链路冒烟
cargo run -p metis-agent --example probe -- --mode mock
```

## 2. Windows 实机人工验收清单

自动测试无法完全替代真实桌面交互，涉及 UI 或平台层大改时需在真机复核：

- **窗口与图标**：正常显示时任务栏与 `Alt+Tab` 出现 Metis G5 图标，隐藏后退回托盘；单实例重复启动直接唤醒现有窗口；切换应用焦点归还正常。
- **G5 双主题**：在设置「外观与通用」中切换「跟随系统 / 银白陶瓷 / 黑曜石」（或以 `METIS_THEME=ceramic` / `METIS_THEME=obsidian` 启动），确认对话区、表格、代码块、斜杠菜单、设置弹窗与欢迎标均无对比度异常或裁切。
- **中文输入与快捷键**：微软拼音组字与选词期间 `Enter` / `Esc` / 方向键不被应用误吞；`Alt + Shift + X` 呼出与隐藏稳定；长回复 CJK 标点无孤立行首。
- **记忆与技能实机**：
  - 输入 `/` 可看到 `~/.agents/skills` 与 `~/.metis/skills` 中的真实技能；
  - 选中 `/<skill-name>` 提交后，模型通过 `builtin__read_file` 读取 `SKILL.md` 并执行；
  - 在「记忆与技能」中新增、忘记、撤销记忆，以及点击打开 `MEMORY.md` / `SOUL.md` / 技能目录均生效。
- **安全边界实机**：在「限制访问」下查询本机配置或写入 `~/.metis/workspace/` 免审批；写入工作区外或修改 `SOUL.md` / 技能文件触发审批条；尝试读写 `config.toml` 或 `metis.db` 被硬拒绝。
- **图片粘贴与预览实机**：主编辑框 `Ctrl+V` 粘贴截图/浏览器图片/资源管理器图片文件显示缩略图与 `#图片N` 引用，纯路径与 URL 按文本；点击缩略图可放大预览并关闭，点击移除按钮或删除引用 token 时其余图片编号不变且不复用；仅图发送后气泡与会话恢复保留引用和图片。

历史分阶段实测记录保留在 [1a-windows.md](validation/1a-windows.md)、[1b-agent.md](validation/1b-agent.md)、[2-desktop.md](validation/2-desktop.md)。
