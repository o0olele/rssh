# 终端优先工作区与会话导航（P0 + P1）

| 元信息 | 值 |
| --- | --- |
| Plan ID | `2026-12-12-terminal-first-workspace` |
| 日期 | `2026-12-12` |
| 状态 | `Completed` |
| 负责人 | Codex |
| 关联文档 | [产品愿景](../vision.md) · [UI/UX 规范](../ui-ux-spec.md) · [已知问题](../known-issues.md) |

## 1. 背景与目标（Background & Goals）

按已展示的终端优先方案优化多会话协作。默认宽度 1100px 下两侧同时停靠只剩 492px。后台传输可能占用另一个终端的中断键，并遮挡 Agent 输入框。同名克隆难以区分，命令面板中正在使用的终端排在大量命令之后。

## 2. 非目标与边界（Non-Goals）

限本轮 P0、P1。沿用当前配色、字号、窗口尺寸与键位。保留现有 SSH、传输协议和 Agent 绑定及授权行为。暂不做 P2 欢迎页、表单或全局改色，不新增收藏存储或独立传输管理器。

## 3. 架构与接口设计（Architecture & Technical Spec）

- 工作区按视口、字号、终端字宽与两栏偏好计算实际布局。优先为单个终端保留 80 列，空间不足时临时收起会话栏，支持浮动访问，恢复时不改用户保存的偏好。
- 分离活动窗格的传输取消与后台传输展示。按窗格 ID 定位任务与终端，进度浮层随终端区域布局，后台仅显示来源及进度。
- 统一会话显示名，在同名时区分窗格。Agent 跳转时复核绑定，保持草稿及授权。命令面板按打开的终端、最近连接、保存的配置、上下文及通用命令生成可搜索列表，支持键鼠连续滚动。

## 4. UI/UX 规范对齐

对齐[窗口布局](../ui-ux-spec.md#window-layout)、[文件传输](../ui-ux-spec.md#zmodem-transfer)、[Agent 抽屉](../ui-ux-spec.md#agent-drawer)、[命令面板](../ui-ux-spec.md#command-palette)与[快捷键](../ui-ux-spec.md#windows-keyboard-shortcuts)。保留标题栏、状态栏高度与抽屉宽度范围。沿用 Ctrl+B、Ctrl+K、Ctrl+Shift+A、Ctrl+C 与 Esc，保留模态和弹层优先处理。

## 5. 拆解任务清单（Task Breakdown）

- [x] P0 隔离取消快捷键，解决传输遮挡与跨窗格定位。
- [x] P0 自适应布局、临时会话栏和恢复偏好。
- [x] P1 同名标签、状态及 Agent 来源与定位。
- [x] P1 命令面板分组、排序、高亮和连续滚动。
- [x] 增补回归测试、规范及变更记录。

## 6. 验收标准与验证方式（Acceptance Criteria & Verification）

使用 VS x64 开发者环境及原 Cargo 目录，先执行 `cargo check -p rssh-app --locked`，再执行 `cargo test -p rssh-app --locked`，按涉及范围验证终端度量。

1. A 正在传输时，B 的 Ctrl+C 仍发给 B。状态栏定位 A 后可取消 A。Agent 输入区不被传输覆盖。
2. 以 650、1100 和宽屏宽度切换抽屉及会话栏。终端可见，侧栏可访问，关闭抽屉后恢复偏好，手动拖拽可用。
3. 打开两个同名终端并切换。标签和命令结果可区分，Agent 可返回原绑定窗格，失效绑定不可跳转。
4. Ctrl+K 输入主机、命令及模糊查询，核对分组、匹配高亮、方向键跨越九项、滚轮、回车和 Esc。检查双主题与窄宽布局。

## 7. 风险与回滚策略（Risks & Mitigations）

避免布局变化触发偏好写入、异步更新后跳错目标和快捷键抢占。以现有窗格身份复核目标，保留测试覆盖。可分别回退窗口布局、传输交互、标识和面板改动，无需数据迁移。

## 8. 完成记录（Completion Log）

- 2026-12-12 用户在评审终端优先方案后明确确认“开始p0+p1”。
- 完成日期为 2026-12-12。
- VS 2026 x64 环境下 `cargo check -p rssh-app -p rssh-terminal --locked` 与两包格式检查通过。`cargo test -p rssh-app -p rssh-terminal --locked --no-fail-fast` 通过 84 项，失败 0 项。项目原有依赖外部 OpenSSH 和 lrzsz 的集成测试按默认配置忽略 1 项。
- Windows 隐藏原生窗口验证了 650、1100、1520px 三档布局、跨阈值拖拽、焦点恢复、后台上传与终端中断隔离、传输来源跳转、同名分屏与 Agent 返回、命令面板滚轮和键盘导航。默认窗口展开抽屉仍可容纳至少 80 列。Agent 绑定测试使用应用内测试对象和本地 SSH 回环服务。
- 已同步 [CHANGELOG](../../CHANGELOG.md) 的 Unreleased、[UI/UX 规范](../ui-ux-spec.md) 与[已知问题 UI-01](../known-issues.md)。
