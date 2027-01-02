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

### 当前自动测试覆盖面（592 项测试，随全量门禁实测更新）

- **`metis-core`**：三层路径与硬保护分类、TOML 配置（含 MCP 双传输互斥与遗留 HTTP 优先兼容、SHA-256 执行指纹）、`mcp_import` JSON 正反例与错误不回显秘密、本地命令防误触发、SQLite 迁移/FTS5/恢复/重做截断、标准 `SKILL.md` 多目录发现与覆盖、分层记忆解析/密钥检测/防误删/撤销栈。
- **`metis-agent`**：`StopReason::ToolUse` 与 `finish_reason=length` 同步中止、回执防重放、MCP 白名单/凭据隔离/跨域重定向/Job Object 子进程回收、stdio `cwd`/逐项 `argv`/`env` 真实 fixture 回传、`.cmd` 批处理参数安全与孙进程回收、PATHEXT 程序解析与失败不泄密、4 原语审批流与超时暂停、记忆与技能权限矩阵与脱敏/防误删拦截、日志脱敏。
- **`metis-desktop`**：GFM Markdown 解析与 CJK 避头尾断行、G5 双主题解析与矢量图标状态、回环 E2E（模型配置与续聊、排队与 `steer`、独立翻译、MCP 联网来源（HTTP Bearer 回归）、stdio 确认门禁/重启恢复/执行变更信任失效/凭据回滚与生命周期/JSON 导入不覆盖、原地重做、记忆与技能多目录发现及动态 Prompt 刷新）；主编辑框图片粘贴/缩略图/多模态发送（真实 `image_url` data URL、仅图消息、非连续编号与恢复、原子插入锚点与 FIFO 粘贴队列、忙碌会话拒绝并保留草稿、已知/未知视觉能力与明确 provider 拒绝记忆、通用 400 不误判）。

### 探针工具（可选独立实测）

```powershell
# 本地 mock 全链路冒烟
cargo run -p metis-agent --example probe -- --mode mock
```

## 2. Windows 实机人工验收清单

自动测试无法完全替代真实桌面交互，涉及 UI 或平台层大改时需在真机复核：

- **窗口与图标**：正常显示时任务栏与 `Alt+Tab` 出现 Metis G5 图标，隐藏后退回托盘；单实例重复启动直接唤醒现有窗口；切换应用焦点归还正常。
- **G5 双主题**：在设置「通用」中切换「跟随系统 / 银白陶瓷 / 黑曜石」（或以 `METIS_THEME=ceramic` / `METIS_THEME=obsidian` 启动），确认对话区、表格、代码块、斜杠菜单、设置页与欢迎标均无对比度异常或裁切。
- **中文输入与快捷键**：微软拼音组字与选词期间 `Enter` / `Esc` / 方向键不被应用误吞；`Alt + Shift + X` 呼出与隐藏稳定；长回复 CJK 标点无孤立行首。
- **记忆与技能实机**：
  - 输入 `/` 可看到 `~/.agents/skills` 与 `~/.metis/skills` 中的真实技能；
  - 选中 `/<skill-name>` 提交后，模型通过 `builtin__read_file` 读取 `SKILL.md` 并执行；
  - 在「记忆与技能」中新增、忘记、撤销记忆，以及点击打开 `MEMORY.md` / `SOUL.md` / 技能目录均生效。
- **MCP 双传输与导入实机**（隔离验收使用 `METIS_HOME` 指向临时目录，并由测试 harness 或独立辅助程序通过 `RuntimeBridge::start_at` 注入 `MemoryCredentialStore`，不触碰真实凭据管理器）：在 Obsidian 与 Ceramic 双主题下核对「粘贴 JSON 导入」多候选选择与错误提示、本地 stdio 参数/环境变量逐行编辑与遮罩、完整命令信任确认弹窗（环境值不回显）、工具目录发现与勾选；核对保存/重启未自动执行未确认命令，确认后启动与退出回收正常，HTTP Bearer 服务不受影响。
- **安全边界实机**：在「限制访问」下查询本机配置或写入 `~/.metis/workspace/` 免审批；写入工作区外或修改 `SOUL.md` / 技能文件触发审批条；尝试读写 `config.toml` 或 `metis.db` 被硬拒绝。
- **图片粘贴与预览实机**：主编辑框 `Ctrl+V` 粘贴截图/浏览器图片/资源管理器图片文件显示缩略图与 `#图片N` 引用，纯路径与 URL 按文本；点击缩略图可放大预览并关闭，点击移除按钮或删除引用 token 时其余图片编号不变且不复用；仅图发送后气泡与会话恢复保留引用和图片。

## 3. 模型设置回归

使用隔离的 `METIS_HOME`、模拟服务商和测试数据。截图与日志不得包含真实密钥。

| 场景 | 预期结果 |
| --- | --- |
| 双主题与小窗 | Obsidian、Ceramic 分别检查四个标签的常规与最小窗口布局。详情可滚到末项，测试和保存按钮始终可见。 |
| 切换与测试 | 首页切换模型后检查持久化结果。在其他服务商详情选择测试目标、测试并保存，原对话模型保持不变。 |
| 模型草稿 | 手动输入后按 Enter，或从模拟接口拉取、筛选并多选。切换标签后草稿仍在。分别检查继续编辑、放弃更改、保存并返回。 |
| 凭据与异步结果 | 新建服务商或更换地址时不沿用旧地址的密钥。请求期间修改测试目标或关闭添加浮层，旧响应不得覆盖新状态。 |

**2027-01-01 实测记录（`4d89cbd`）**：工作区 482 项测试通过。Windows 上目检两套主题、四个标签、两档窗口共 16 张截图，并检查服务商预设、详情、添加浮层和小窗底栏。隔离配置下验证了切换当前模型、手动添加、保存并返回，以及回环接口拉取、筛选、多选和保存。未使用真实服务商密钥联网验证，未完整覆盖中文 IME 与多屏 DPI。

历史分阶段实测记录保留在 [1a-windows.md](validation/1a-windows.md)、[1b-agent.md](validation/1b-agent.md)、[2-desktop.md](validation/2-desktop.md)。
