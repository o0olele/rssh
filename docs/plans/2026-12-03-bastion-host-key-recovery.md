# 堡垒机主机密钥换钥恢复

| 元信息 | 值 |
| --- | --- |
| Plan ID | `2026-12-03-bastion-host-key-recovery` |
| 日期 | `2026-12-03` |
| 状态 | `Completed` |
| 负责人 | RSSH Team (Orchestrator + Codex) |
| 关联文档 | [产品愿景](../vision.md) · [UI/UX 规范](../ui-ux-spec.md) · [已知问题](../known-issues.md) |

## 1. 背景与目标（Background & Goals）

堡垒机更换主机密钥时，RSSH 显示旧、新指纹，并允许用户核对后单次接受或持久替换。默认保留中止连接，吊销密钥立即拒绝。支持查找 OpenSSH `|1|` 哈希主机条目，覆盖默认端口和显式端口。

## 2. 非目标与边界（Non-Goals）

- 主机证书、CA 签名验证和新的主机密钥算法不在本次范围。沿用已允许算法和现有密钥校验入口。
- 在 Windows x64 环境完成回归验证。文件更新仍采用跨平台 Rust 接口。

## 3. 架构与接口设计（Architecture & Technical Spec）

- `rssh-ssh` 在现有端点匹配中验证 `|1|` 的 Base64 盐和 HMAC-SHA1 摘要。优先复用锁文件已有的 `hmac 0.13.0` 与 `sha1 0.11.0`。
- 真实换钥发出带旧、新算法和指纹的 `HostKeyChallenge`。关闭或取消提示中止连接。`AcceptOnce` 仅应用于当前连接，`ReplaceAndTrust` 持久化成功后才允许继续认证。
- `KnownHostsStore::replace_host_key` 在共享的写入锁下重新读取并验证目标端点及收到的公钥。只处理冲突的同算法普通条目，保留其他端点、算法和标记条目。含逗号分隔别名时只剥离目标别名。通配条目通过目标排除项保留对其他主机的适用范围。使用同目录临时文件同步写入并原子替换。

## 4. UI/UX 规范对齐

遵循[主机密钥校验弹窗](../ui-ux-spec.md#host-key-verification)与[色彩 Token](../ui-ux-spec.md#color-tokens)。变更弹窗显示 `#F87171` 高危警示和等宽 SHA-256 指纹对比。`Abort Connection` 为主操作，`Enter` 和 `Esc` 均可安全中止。`Accept Once` 为次级操作，`Replace Host Key` 使用克制的红色描边且不获得默认焦点。

## 5. 拆解任务清单（Task Breakdown）

- [x] 实现哈希端点匹配并覆盖 22 端口、非默认端口、错误端点与吊销条目。
- [x] 实现显式换钥决策、锁内复核和原子写入，覆盖同行别名及其他算法保留。
- [x] 接入应用弹窗的指纹对比、安全默认动作和次级动作。
- [x] 运行单元、回环和工作区回归，更新变更日志与已知问题。

## 6. 验收标准与验证方式（Acceptance Criteria & Verification）

- 单元测试验证哈希匹配、文件替换、同行别名保留、其他算法保留，以及吊销密钥拒绝。
- `rssh-ssh` 本机回环验证默认拒绝、单次信任后文件内容保持原样、持久替换后重新连接通过校验。
- 打开变更弹窗，检查告警颜色、旧新算法与等宽指纹、主次按钮、焦点和快捷键。分别验证单次接受及持久替换。
- 初始化 `vcvars64.bat`，确认首个 `link.exe` 为 MSVC。依次运行 `cargo check -p rssh-ssh -p rssh-app --locked`、`cargo check --workspace --locked` 和 `cargo test --workspace --locked`。检查 GPUI 依赖保持 `gpui-kit 0.12.0` 与 `gpui-pre 0.3.15`，工作区检查为零错误、零告警。

## 7. 风险与回滚策略（Risks & Mitigations）

未经独立核对就接受变更可能连接到被冒用的堡垒机。弹窗保留 MITM 提示及安全默认操作。若在用户确认期间目标记录再次变动，阻止过时的替换决策。文件写入失败时中止连接并保留现有记录。回滚应用到中止式换钥流程时，用户可依据独立核对的指纹处理已更新的记录。

## 8. 完成记录（Completion Log）

- 完成日期为 `2026-12-03`。
- 在 `vcvars64.bat` 初始化的 VS x64 环境中，`where.exe link.exe` 首项为 MSVC 14.38 x64。`cargo check -p rssh-ssh -p rssh-app --locked` 和 `cargo check --workspace --locked` 均为 0 错误、0 告警。依赖树确认 `gpui-kit 0.12.0` 使用 `gpui-pre 0.3.15`，独立 `gpui` 条目为 0。
- `cargo test --workspace --locked` 共 116 项通过、0 项失败。已有的 OpenSSH 与 `lrzsz` 互通用例按默认配置跳过。`rssh-ssh` 的 36 项测试全部通过，其中包括 17 项存储测试，以及覆盖拒绝、取消、单次接受、替换后重连、过期决策和吊销的回环测试。
- 使用应用内 GPUI 窗口渲染和事件分发，在 Obsidian Slate 与 Porcelain Mist 各通过 5 个场景，验证主题颜色、`Abort Connection` 默认焦点、`Enter` 和 `Esc` 中止，以及两个次级动作的决策回传。桌面截图验收受原生窗口服务不可用限制。
- 已更新 [CHANGELOG](../../CHANGELOG.md#unreleased) 与 [已知问题 SSH-04](../known-issues.md#resolved)。
