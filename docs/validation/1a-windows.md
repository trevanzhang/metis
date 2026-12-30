# Phase 1A Windows 验证记录（apps/neogent-desktop）

记录日期：2026-12-30。范围仅限 `apps/neogent-desktop`。本文件区分「已自动验证」与「待实机人工复测」；未实际执行的实机交互项一律如实标注，不伪造结果。

## 1. 构建环境与依赖选型

| 项目 | 值 |
| --- | --- |
| 工具链 | rustc 1.96.0 (ac68faa20 2026-05-25)，cargo 1.96.0（由根 `rust-toolchain.toml` 固定，未修改） |
| 平台 | Windows 11 Pro 10.0.26300，x86_64-pc-windows-msvc |
| GPUI | `gpui = "=0.2.2"`（`gpui-macros =0.2.2`） |
| 托盘 / 热键 | `tray-icon = "=0.24.1"`，`global-hotkey = "=0.8.0"` |
| 其他 | `tokio = "=1.55.1"`（rt-multi-thread/sync/time/macros）、`unicode-segmentation = "=1.14.0"`、`raw-window-handle = "=0.6.2"`、`windows = "=0.61.3"` |
| Release 产物 | `target/release/neogent-desktop.exe` |
| Release 大小 | 9,044,480 字节（约 8.63 MiB） |

### GPUI 版本与 `gpui-component` 取舍

- 选用 `gpui 0.2.2`：`gpui 0.3.0` / `gpui-macros 0.3.0` 在当前固定工具链 rustc 1.96.0 上编译失败（`E0658: unstable library feature 'trim_prefix_suffix'`），无法在不升级/替换工具链的前提下使用。
- 未引入 `gpui-component`：其 `1.2.0` 版本依赖 `gpui = "=0.3.0"`，与 `gpui 0.2.2` 不兼容。Phase 1A 的顶部栏、胶囊输入框、菜单、临时卡片、命令菜单与 Markdown 视图均基于 GPUI 0.2.2 原生元素与自定义 `Element` 实现，没有引入组件库。
- 所有交互控件依赖 GPUI 的 `StatefulInteractiveElement`（`Div` 需 `.id(...)` 后才具备 `on_click`/`on_mouse_*`），自定义文本绘制使用 `window.text_system().shape_text` 与 `paint_quad`。

## 2. 实现要点摘要

- **窗口与平台**：`src/platform/windows/`
  - `single_instance.rs`：`Local\neogent-desktop-single-instance` 命名互斥量判定主/副实例；副实例通过带用户 SID 的命名管道发送 `wake\n` 后直接退出，主实例监听管道并显示窗口。
  - `tray.rs`：程序化 32x32 托盘图标；菜单「显示/隐藏」（按可见性切换文案）、「固定/取消固定」（按固定状态切换文案）、「快捷键设置」、「退出」。
  - `hotkey.rs`：默认 `Alt+Shift+X`，预设 `Ctrl+Alt+Space`、`Win+Shift+X`，支持自定义解析（至少一个修饰键）；`global-hotkey 0.8.0` 使用 `MOD_NOREPEAT`，另加 350ms 去抖；新快捷键先注册成功再注销旧绑定的策略，冲突时保留旧绑定并返回 `HotkeyStatus::Conflict`（记录原因），不崩溃；退出时显式注销。
  - `window.rs`：`ToolWindow` 化（移除 `WS_EX_APPWINDOW`、加 `WS_EX_TOOLWINDOW`、去掉最大化/最小化按钮、保留 `WS_THICKFRAME`）；关闭按钮/Alt+F4 经 `on_window_should_close` 仅隐藏；显示使用原始 Win32 `ShowWindow + SetWindowPos(HWND_TOP) + SetForegroundWindow + Alt 轻敲 + SetFocus`，绕开 GPUI 0.2.2 隐藏窗口的延迟 `initial_placement`；焦点恢复前校验目标 HWND 存在、可见且进程一致；失焦自动隐藏前检查前台进程，排除自身进程与输入法/输入宿主进程。
  - `display.rs`：按显示器 DPI 换算 DIP，保存每显示器的相对位置/尺寸，默认 480x720 DIP、最小 360x440 DIP，12 DIP 工作区边距，显示器移除后收回可见区域。
- **UI / 输入 / 视图**：`src/ui/`
  - `theme.rs`、`text_layout.rs`、`input.rs`、`markdown_view.rs`、`mod.rs`。
  - `NeogentView` 同时实现 `Render`、`Focusable`、`EntityInputHandler`；`InputElement` 自定义 `Element` 调用 `window.handle_input` + `ElementInputHandler`，原生接入 Windows IME（组合文本以 UTF-16 范围与 UTF-8 状态互转，组合区间带下划线）。
  - 键位优先级：IME 组合或 120ms 提交保护期内 `Enter/Esc` 不发送不隐藏；`Esc` 依次消费：命令菜单 -> 临时卡片/队列编辑 -> 隐藏并恢复前台；空闲 `Enter` 发送/执行命令，`Shift+Enter` 换行；运行中 `Enter` 入队（可编辑/删除），`Ctrl+Enter` 产生「调整当前任务」回显。
  - `SelectableText` 自定义 `Element` 支持跨消息块鼠标选择与复制，流式追加时保留选择；`ReadingState` 判断是否贴底，阅读历史时不强制滚动，仅显示「回到底部」。
  - Markdown 解析器 `src/markdown.rs` 支持段落、标题、有序/无序列表、围栏代码块（带复制按钮）、行内代码、加粗、`[text](url)`/`<url>`/裸链接（经 `ShellExecuteW` 仅打开 http/https 默认浏览器）。
- **运行时与基准**：`src/runtime.rs` 提供 UI 线程与 Tokio 后台运行时之间的显式命令/事件通道，当前发送本地回显 `AppEvent`（不发起网络请求，不依赖 `neogent-agent`）；`src/metrics.rs` 在 `--bench-startup` 或 `NEOGENT_BENCH=1` 时输出冷启动（main -> 窗口创建 -> 首帧 -> 输入聚焦 -> 首字符）与常驻唤醒（热键 -> 可见 -> 首帧 -> 首字符）分段耗时及 P50/P95 汇总。

## 3. 自动验证结果（已执行）

以下命令均在 worktree 根目录 `C:\Users\ferri\orca\workspaces\neogent\impl-desktop` 执行并全部通过：

| 命令 | 结果 |
| --- | --- |
| `cargo fmt --all -- --check` | 通过 |
| `cargo check -p neogent-desktop --all-targets` | 通过，无警告 |
| `cargo test -p neogent-desktop` | 通过：68 passed, 0 failed |
| `cargo clippy -p neogent-desktop --all-targets -- -D warnings` | 通过，无警告 |
| `cargo build --release -p neogent-desktop` | 通过，产物 9,044,480 字节 |

单元测试分布：

| 模块 | 数量 | 覆盖点 |
| --- | --- | --- |
| `markdown::tests` | 11 | 段落/标题/列表/代码块/围栏未闭合/链接/行内代码/加粗/纯文本提取 |
| `metrics::tests` | 7 | P50/P95 统计、空样本/失败样本、冷启动与唤醒 trace 断点、bench 参数与环境变量解析 |
| `platform::windows::display::tests` | 8 | 工作区尺寸适配、12 DIP 边距 clamp、每显示器 placement 解析、多显示器收回 |
| `platform::windows::hotkey::tests` | 6 | 默认/预设/自定义组合解析、非法组合拒绝、修饰键要求、去抖、在 keystroke 转换 |
| `platform::windows::single_instance::tests` | 1 | 每用户管道名唯一且合法 |
| `platform::windows::tray::tests` | 2 | 菜单 ID 映射、托盘图标像素形状 |
| `platform::windows::window::tests` | 4 | 焦点恢复校验（销毁/隐藏/HWND 复用/自身进程）、失焦自动隐藏判定、IME 进程名、外链协议白名单 |
| `runtime::tests` | 4 | 本地回显事件序列（RunStarted/ToolRequested/SourcesAttached/TextDelta/ToolFinished/RunFinished）、分块 |
| `settings::tests` | 4 | 默认值与 sanitize、非法热键回退、placement/pin 往返、损坏配置回退 |
| `state::tests` | 12 | Esc 消费优先级、Enter 动作矩阵、IME 提交保护、本地命令解析与 `/resume` 会话过滤、四态切换与 CLI 参数、选择保留、阅读状态、队列编辑 |
| `ui::input::tests` | 3 | UTF-16/UTF-8 往返（CJK/代理对）、字素级编辑与换行、布局回退 |
| `ui::markdown_view::tests` | 2 | inline runs 字节覆盖与链接区间、纯文本分块与渲染顺序一致 |
| `ui::tests` | 2 | 四态循环覆盖、fictional 会话消息非空 |
| `ui::text_layout::tests` | 2 | 字符边界 clamp、空布局行高 |

### 已执行的运行时冒烟（非完整人工验证）

- 使用 **debug** 构建（`target/debug/neogent-desktop.exe`）与临时 `NEOGENT_HOME=<worktree>/target/bench-home` 启动：`--bench-startup --demo resume`。进程正常存活（任务管理器可见，内存约 100 MB），stderr 输出冷启动基准行：
  - `process_load_ms=581.63`（debug 构建，仅作链路验证，不代表 Release 指标）
  - `main_to_window_ms=362.93`、`main_to_focus_ms=419.32`、`main_to_first_frame_ms=423.23`、`total_process_to_focus_ms=1000.95`
- 主实例运行期间再次启动同命令：副实例退出码 0，stderr 输出「已有实例在运行，已请求其显示窗口。」，主实例未崩溃（走 SecondInstanceWake 通道）。
- 冒烟后已结束进程并删除临时 `target/bench-home` 目录。**未**进行窗口内容、托盘菜单、真实热键触发、IME 组合、跨应用焦点恢复等人工操作。

## 4. 待实机人工复测清单

以下项目必须在带桌面会话的真实 Windows 环境人工逐项确认，当前状态均为「待实机人工复测」：

| # | 验证项 | 操作步骤 | 期望 | 状态 |
| --- | --- | --- | --- | --- |
| 1 | 单实例与唤醒 | Release 启动主实例；隐藏窗口后再次启动 exe | 不出现第二个窗口/托盘图标；主实例被唤出并获得焦点 | 待实机人工复测（自动冒烟仅确认副实例退出 0 与主实例存活） |
| 2 | 托盘菜单 | 右键托盘图标；切换显示/隐藏、固定/取消固定、快捷键设置 | 文案随状态切换；托盘菜单弹出时窗口不被误隐藏；无任务栏/Alt-Tab 按钮 | 待实机人工复测 |
| 3 | 退出与热键注销 | 从托盘或「更多」菜单退出；退出后在其他应用按 `Alt+Shift+X` | 进程退出、托盘图标消失、热键不再触发 | 待实机人工复测 |
| 4 | 全局热键与长按 | 按 `Alt+Shift+X` 显示/隐藏；长按不放；打开设置切换 `Ctrl+Alt+Space` / `Win+Shift+X` / 自定义组合 | 每次按下只切换一次；新组合立即生效；长按不抖动 | 待实机人工复测（组合解析/去抖仅有单测） |
| 5 | 热键冲突 | 先用其他程序占用某组合，再在设置中选择该组合 | 不崩溃、托盘与窗口仍可用、设置面板显示黄色冲突提示并保留原生效组合 | 待实机人工复测 |
| 6 | Excel / 浏览器焦点归还 | 分别在前台为 Excel、浏览器时按热键唤出，按 `Esc` 隐藏 | 窗口保持在原前台窗口所在显示器；Esc 后原窗口重新获得焦点；目标已关闭时静默忽略 | 待实机人工复测（判定逻辑有单测） |
| 7 | 点击别处自动隐藏 | 未固定时点击其他应用/桌面；点击托盘菜单、+ 菜单、更多菜单、IME 候选窗 | 点击其他应用后隐藏且不抢回焦点；自身菜单与 IME 候选不触发误隐藏 | 待实机人工复测（IME 进程名与判定逻辑有单测） |
| 8 | 固定模式 | 打开固定后点击其他应用 | 窗口保持可见；取消固定后恢复失焦隐藏 | 待实机人工复测 |
| 9 | 微软拼音输入 | 微软拼音：输入拼音（组合下划线）、方向键选词、数字/空格上屏、`Esc` 取消组合、组合中按 `Enter` | 候选窗跟随光标；组合与候选期间 `Enter/Esc/方向键` 由 IME 消费，不上屏发送/不隐藏窗口；空格上屏后不会触发发送 | 待实机人工复测（GPUI 0.2.2 在 `marked_text_range` 存在时跳过应用层按键，仍需实机确认） |
| 10 | 空会话欢迎页与建议 | `--demo empty`；点击「问个问题 / 翻译文本 / 联网搜索」；已有草稿时再看建议 | 空态上半部纯暗色 + 下半部蓝色渐变；建议左对齐竖排；点击只填入不发送且不覆盖已有草稿 | 待实机人工复测 |
| 11 | 输入框与多行 | 粘贴多行文本；输入超过 6 行；滚轮查看；检查空态发送按钮 | 胶囊 `#1F1F1F`、占位文案「输入消息，或按 / 查看命令」；最多 6 行后内部滚动；空内容发送按钮置灰；模型占位名可点击打开设置 | 待实机人工复测 |
| 12 | 命令菜单与临时卡片 | 输入 `/`、`/new`、`/resume`、`/resume FOF`、`/demo running`；`Esc` 关闭菜单/卡片 | 菜单在输入框上方过滤显示；方向键选择、Enter 执行；Esc 先关菜单再关卡片最后才隐藏窗口 | 待实机人工复测（过滤与 Esc 优先级有单测） |
| 13 | 四态演示与流式 | 更多菜单/`Ctrl+Shift+D`/`/demo` 切换四态；运行态观察追加；阅读历史时观察提示 | 空会话/续聊/长草稿/运行中视觉正确；运行态底部工具状态更新、流式追加；历史有消息时不闪回欢迎页；非贴底时仅显示「回到底部」不抢滚动 | 待实机人工复测 |
| 14 | 发送、队列与调整 | 空闲发送得到本地回显；运行中连续 Enter 入队、编辑/删除；`Ctrl+Enter` | 本地回显完成且 commit 计数递增；队列项可编辑/删除；完成后自动处理队首；`Ctrl+Enter` 显示「调整当前任务」回显 | 待实机人工复测 |
| 15 | Markdown 渲染与选择 | 续聊/回显中检查标题、列表、加粗、行内代码、代码块复制、链接；鼠标拖选历史文本时等待流式追加 | 样式正确；复制按钮文案变「已复制」；http/https 链接经默认浏览器打开；选择不被流式刷新打断 | 待实机人工复测（解析/区间有单测） |
| 16 | 多显示器与 DPI | 100% 与 150% 缩放显示器各一；在不同显示器唤出、移动、缩放、改大小；拔掉副屏 | 按前台窗口所在显示器打开并恢复该屏最近尺寸/位置；四周保留 ≥12 DIP；拔屏后自动收回可见区域并夹紧 | 待实机人工复测（几何计算有单测） |
| 17 | 窗口外观与拖动 | 拖动顶部空白区移动；拖动四边缩放；缩至最小尺寸 | 480x720 默认、最小 360x440 DIP；四边可调；暗色背景、`#383838` 1 DIP 边框、12 DIP 圆角；右上角按钮有悬停/焦点态与 tooltip | 待实机人工复测 |
| 18 | 冷启动与常驻唤醒延迟 | Release 下 `neogent-desktop.exe --bench-startup`，多次冷启动；热键唤出后立即输入首字符；正常退出查看汇总 | 输出 `[bench] cold_start ...`、`[bench] wake ...` 与 P50/P95 `summary` 汇总行，供后续阶段建基线 | 待实机人工复测（本次只验证 debug 启动链路与日志字段） |

## 5. 已知边界

- 本阶段不接入真实网络、模型与 `neogent-agent`；回复、来源链接、续聊/运行消息与任务状态均为本地回显或虚构演示数据。
- 仅 Windows 目标实现平台层；`gpui-component` 因版本不兼容未引入，后续如升级工具链可再评估。
- 焦点归还、点击外部隐藏、IME 候选窗不误隐藏、多显示器 DPI 切换与磁盘卸载收回均依赖真实 Windows 桌面与硬件环境，必须按第 4 节人工复测后才能在验收文档中标记通过。
