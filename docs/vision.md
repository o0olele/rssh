# RSSH 产品愿景与架构蓝图

## 产品愿景

RSSH 是一款 Windows 优先、面向跨平台的原生 Rust SSH 客户端。终端渲染目标为 **60–120 fps**，采用 Linear、Zed、Ghostty 一类克制的现代桌面美学，支持键盘优先操作。应用运行采用零外部二进制依赖，终端、SSH 与文件传输由应用原生实现。 [架构师 UI/UX 规范](ui-ux-spec.md)

## WindTerm 2.6.0 对标与取舍

- **继承并超越**。提供可复用的 SSH 会话管理（分组、标签、色彩、OpenSSH 导入、跳板机）、多标签与横竖分屏、终端搜索与关键词高亮、命令级历史与 OSC 133/7 Shell 集成、快捷命令、同步输入，以及原生零外部依赖的 **ZMODEM（`rz`/`sz`）终端内传输**。
- **剥离历史包袱**。舍弃 Qt 5.15.2 的重桌面工具栏与 QSS 样式，以及外置 `lrzsz 0.12.20`（`rz.exe`/`sz.exe`）、`VcXsrv`、`WinPty` 子进程和 3,809 份静态旧字典。
- **明确优先级**。ZMODEM（`rz`/`sz`）是 MVP 一等公民。SFTP 和端口转发在后续阶段交付，通过会话、连接、通道与视图分离和通用传输状态模型预留扩展接口。 [WindTerm 2.6.0 REA 调研归档](research/windterm-2.6.0-rea-report.md)

## 技术栈基线

| 领域 | 选型与用途 |
| --- | --- |
| 原生 UI | `gpui-kit 0.12.0`，锁定 `gpui-pre =0.3.15`，统一 GPUI 类型来源。 |
| SSH | `russh 0.65.4`，SFTP 阶段接入 `russh-sftp 4.0.0`。 |
| 终端 | `alacritty_terminal 0.26.0` 负责 VT 状态，自定义 GPUI `TerminalElement` 负责绘制和终端交互。 |
| ZMODEM | `rssh-zmodem` 封装并补强 `zmodem2 0.7.3`。 |
| 异步运行时 | `tokio 1.54.1`，自建有界通道桥接 SSH I/O 与 GPUI。 |
| OpenSSH 导入 | `ssh2-config 0.9.0`，显式提示无法解析或无法兑现的连接语义。 |
| 凭据 | `keyring 4.2.0` 存储系统凭据，可选便携保险库采用 `argon2 0.6.0` + `chacha20poly1305 0.11.0`。 |
| 对话框 | GPUI 原生对话框，文件与目录选择接入 `rfd 0.18.0`。 |

## Cargo Workspace 五层架构

箭头表示应用层的调用与组装关系。

```mermaid
flowchart TD
    app["rssh-app · GPUI 应用与交互"]
    ssh["rssh-ssh · 连接与通道"]
    terminal["rssh-terminal · 终端状态与绘制"]
    zmodem["rssh-zmodem · 协议与传输状态"]
    config["rssh-config · 会话配置与凭据"]
    app --> ssh
    app --> terminal
    app --> zmodem
    app --> config
```

| Crate | 职责与边界 |
| --- | --- |
| `rssh-app` | 承载标题栏、标签、侧栏、分屏、Launchpad、Command Palette、状态栏与 Transfer HUD，组装后台服务与视图。 |
| `rssh-ssh` | 持有 SSH 连接，处理身份验证和主机密钥校验，管理 PTY 与通道生命周期，为跳板机和端口转发预留通道接口。 |
| `rssh-terminal` | 处理 VT 字节流、终端网格、滚动和选区，向 `TerminalElement` 提供绘制及交互所需状态。 |
| `rssh-zmodem` | 处理 `rz`/`sz` 协商、流式文件 I/O、冲突决策与取消，向应用层发布通用传输状态。 |
| `rssh-config` | 持久化会话、分组与偏好，转换 OpenSSH 条目，通过系统凭据库管理密钥引用与凭据。 |

会话保存连接配置，连接管理已认证的 SSH 传输，通道承载 PTY 或未来的子系统与隧道，视图管理标签和分屏焦点。普通字节进入终端解析，协商成功后的 ZMODEM 协议流交给传输状态机。传输模型统一表达方向、文件与批次、进度、速率、ETA、冲突和取消，供 HUD 与未来 SFTP 队列复用。

## 分阶段路线图

| 阶段 | 交付范围 |
| --- | --- |
| Phase 1 (MVP) | 基础工程、现代外壳 UI、核心 SSH 终端、多标签与横竖分屏、会话管理与 OpenSSH 导入、完整 ZMODEM `rz`/`sz`。[首期计划](plans/2026-12-02-foundation-and-mvp.md) |
| Phase 2 (Productivity) | 搜索胶囊、关键词高亮、OSC 133/7 命令大纲与折叠、Quick Snippets 快捷栏、同步输入、ProxyJump 多跳与 Windows Agent（Pageant / OpenSSH Named Pipe）。 |
| Phase 3 (File & Network) | SFTP 侧边或分栏文件面板，复用传输队列与 HUD。本地、远程与动态端口转发隧道管理。 |
| Phase 4 (Security & Ecosystem) | 主密码便携加密保险库（Argon2id + XChaCha20-Poly1305）、多主题市场与导入、锁屏、macOS/Linux 跨平台打磨。 |
