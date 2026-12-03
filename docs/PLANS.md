# 开发计划规范

每项新功能或重大重构使用 `docs/plans/YYYY-MM-DD-feature-name.md`。日期使用 `YYYY-MM-DD`，功能名使用英文 kebab-case。复制以下完整模板，新建计划的状态设为 `Awaiting Approval`。

状态流转为 `Draft` → `Awaiting Approval` → `Approved` → `In Progress` → `Completed`。`Draft` 表示尚在整理的草案，`Awaiting Approval` 表示已提交用户确认，`Approved` 表示已获得明确确认。启动功能编码前必须取得用户确认，开工时设为 `In Progress`。中止的计划可标为 `Cancelled`，并在完成记录说明原因。

任务通过验收后更新状态为 `Completed`，写入完成日期和验证结果，并更新 [CHANGELOG.md](../CHANGELOG.md)。已知问题有变化时同步更新 [known-issues.md](known-issues.md)。

## 标准模板

复制下方 Markdown 内容，保留元信息字段和八个章节。仓库内链接相对于 `docs/plans/` 编写。

```markdown
# <功能名称>

| 元信息 | 值 |
| --- | --- |
| Plan ID | `YYYY-MM-DD-feature-name` |
| 日期 | `YYYY-MM-DD` |
| 状态 | `Awaiting Approval` |
| 负责人 | <确认后填写> |
| 关联文档 | [产品愿景](../vision.md) · [UI/UX 规范](../ui-ux-spec.md) · [已知问题](../known-issues.md) |

## 1. 背景与目标（Background & Goals）

<说明用户场景、预期结果和本期范围。>

## 2. 非目标与边界（Non-Goals）

<列出延期事项、依赖边界与适用平台。>

## 3. 架构与接口设计（Architecture & Technical Spec）

<说明模块职责、接口与数据流、状态和失败处理。>

## 4. UI/UX 规范对齐

<链接 ../ui-ux-spec.md 中的具体章节，列出页面、交互状态和快捷键。>

## 5. 拆解任务清单（Task Breakdown）

- [ ] <里程碑及具体交付项>

## 6. 验收标准与验证方式（Acceptance Criteria & Verification）

<给出验收条目、预期结果、构建与测试命令，以及人工实测步骤。>

## 7. 风险与回滚策略（Risks & Mitigations）

<记录触发条件、影响、缓解措施与回滚范围。>

## 8. 完成记录（Completion Log）

- 完成日期待填写。
- 验证结果与验收摘要待填写。
- 关联 [CHANGELOG](../../CHANGELOG.md) 条目待填写。
```
