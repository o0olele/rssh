# 本机 Agent 凭证复用与模型选择

| 元信息 | 值 |
| --- | --- |
| Plan ID | `2026-12-04-agent-credentials-and-model-selection` |
| 日期 | `2026-12-04` |
| 状态 | `In Progress` |
| 负责人 | 架构师与 Wave 1、Wave 2 实现 Agent |
| 关联文档 | [产品愿景](../vision.md) · [UI/UX 规范](../ui-ux-spec.md) · [已知问题](../known-issues.md) |

## 1. 背景与目标（Background & Goals）

让 RSSH 复用本机 DSH、Codex 与 Claude 的凭证和配置，允许用户为 Profile 保存默认模型，并在 SSH 窗格所绑定的 ACP 会话中切换模型。

## 2. 非目标与边界（Non-Goals）

保持既有 SSH 窗格绑定、隔离和审批机制。Wave 2 集成范围为 `rssh-app`、UI/UX 规范及变更日志。

## 3. 架构与接口设计（Architecture & Technical Spec）

Wave 1 提供 `AgentProfile::default_model`、ACP v1 `ModelsUpdated` 和 `AcpSessionHandle::set_model`。Wave 2 在绑定有效时接收目录，按 Profile 缓存最近发现的选项。当前会话进入 `Ready` 后允许切换，以 Agent 确认的值更新显示。切换失败沿用上次确认值。关闭、断线、换代及更换 Profile 或隔离模式时清空当前会话目录。

## 4. UI/UX 规范对齐

沿用 [Agent 抽屉](../ui-ux-spec.md#agent-drawer) 的 Profile 行、主题 Token 和 `4px` 栅格。模型按钮展开按 provider 分组的滚动列表。Command Palette 提供 `Switch Agent Model`。Settings `Agents` 在 `Adapter` 之后提供 `Default model` 和当前 Profile 的缓存候选。

## 5. 拆解任务清单（Task Breakdown）

- [x] Wave 1 完成本机凭证复用与 ACP 模型目录、默认值、实时切换接口。
- [x] Wave 2 接入会话生命周期、抽屉、Command Palette 和 Settings。
- [x] 同步规范与变更日志。
- [ ] 完成 Windows x64 工作区验收。

## 6. 验收标准与验证方式（Acceptance Criteria & Verification）

覆盖目录更新、切换时的对话和审批保留、Profile 或目标变化后的目录失效、Command Palette 入口与默认模型保存和清空。通过指定的 VS 2026 x64 环境运行包检查、格式检查、锁定依赖的工作区检查和工作区测试。

## 7. 风险与回滚策略（Risks & Mitigations）

用会话运行标识与 SSH 目标绑定抵御迟到事件。以协议确认更新模型，遇到请求失败保留上次确认状态。回滚时撤回 UI 入口与目录消费，保留既有 Profile 和 SSH 审批路径。

## 8. 完成记录（Completion Log）

- 用户在架构师会话中确认凭证复用修复，并明确要求支持模型选择。
- `2026-12-04` 通过格式检查、锁定依赖的工作区检查及 3 项 Agent 原生窗口用例。本机 DSH 完成 ACP v1 `initialize` 和 `session/new`，发现 8 个模型，默认路由为 `litelllm/deepseek-flash`。测试未发送 prompt，Windows Job 中观察到的 6 个进程全部退出。
- `2026-12-04` 工作区测试继续执行所有目标后汇总为 195 通过、5 失败、2 默认忽略，编译无警告。五项既有终端和表单用例在打开隔离剪贴板时收到 Windows 错误 5，尚未执行各自的剪贴板断言。全量验收待通过。
- 关联 [变更日志](../../CHANGELOG.md#unreleased) 已更新。
