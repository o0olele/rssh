# Clone Session（SSH 通道多路复用）

| 元信息 | 值 |
| --- | --- |
| Plan ID | `2026-12-03-clone-ssh-session` |
| 日期 | `2026-12-03` |
| 状态 | `Completed` |
| 负责人 | RSSH Team (Orchestrator + Codex) |
| 关联文档 | [产品愿景](../vision.md) · [UI/UX 规范](../ui-ux-spec.md) · [已知问题](../known-issues.md) |

## 1. 背景与目标（Background & Goals）

堡垒机用户经常需要为同一登录打开多个终端。RSSH 提供与 SecureCRT 命名一致的 **`Clone Session`**，在同一条已认证的 SSH 传输连接上通过 `channel_open_session` → `request_pty` → `request_shell` 打开独立终端标签或分屏，省去 WindTerm 式重连、重新认证和重复输入动态口令（OTP）。已连接窗格使用 `Ctrl+Shift+D` 向右分屏或 `Ctrl+Shift+E` 向下分屏时，默认复用同一条 SSH 传输。[RFC 4254 §5–6](https://www.rfc-editor.org/rfc/rfc4254.html#section-5)

## 2. 非目标与边界（Non-Goals）

- SFTP 子系统及本地、远程端口转发留待 Phase 3。本次拆分出的 `SshTransport` 作为后续功能的底座。
- 遵守服务端显式通道限制。若服务端因 `sshd_config` 的 `MaxSessions 1` 等策略拒绝多开，保留原会话，在克隆窗格反馈失败，并提供一键建立独立新连接的入口。
- 沿用低噪音桌面设计，入口使用现有标签栏、命令面板和快捷键，常驻工具栏维持现有布局。
- 传输和通道层沿用跨平台 Rust 接口，本期在 Windows x64 完成构建与交互验收。计划经用户明确确认后进入开发。

## 3. 架构与接口设计（Architecture & Technical Spec）

### `rssh-ssh` 的传输与通道职责

- 将 SSH 连接拆分为 `SshTransport` 与 `SshChannel`。`SshTransport` 是可 `Clone` 的共享传输句柄，由单一 Tokio 传输 Actor 任务独占持有 `russh::client::Handle<SessionHandler>` 与 `TransportGuard`。Actor 轮询 `Handle` 退出事件，并处理 `OpenChannel` 请求队列。`SshChannel` 管理单条会话通道的输入、输出、PTY 尺寸和关闭。
- 首次连接完成 TCP 建连、主机密钥校验与认证（含多阶段 OTP）后，调用 `open_shell_channel` 打开主通道并向上层暴露 `SshTransport`。后续克隆调用同一 `open_shell_channel`，按顺序打开 session 通道、申请独立 PTY、启动 shell。
- Actor 维护 `active_channels` 与 `pending_opens`。打开请求被受理时记入 `pending_opens`，通道成功交付后转为活动通道，失败或取消则在清理完成后结清。关闭单个标签或分屏只关闭对应的 `Channel`。关闭原会话后，存活的克隆通道继续使用同一传输。仅当最后一条通道关闭且 `pending_opens == 0` 时，Actor 才调用 `client.disconnect()` 优雅断开。
- 若等待 `channel_open_session` 确认期间克隆窗格关闭或取消，Actor 仍接收打开结果。收到迟到的成功确认后显式调用新通道的 `close()`，再结清请求，避免远端残留僵尸 shell。PTY 或 shell 初始化失败时也关闭已打开的通道。
- 每条通道独立消费输出队列，使单通道背压与共享 `russh` 事件循环隔离。传输意外退出时，向所有关联窗格广播 `Disconnected`，并让等待打开的请求以断线结果结束。
- 捕获 `russh::Error::ChannelOpenFailure(reason)`，保留原因并以可区分的错误类型返回应用层。失败仅终止该克隆窗格的打开流程，原窗格和其他活动通道继续运行。

### `rssh-app` 的窗格编排

- 为 `PaneSession` 新增 `connect_cloned(transport: SshTransport, ...)` 入口。每个克隆窗格独立持有 `TerminalEngine`、PTY 尺寸、滚动区、选区，以及 `rssh-zmodem` 的 `StreamDetector` 和传输状态。
- 维护 `transport_id` → 共享通道数映射。状态栏使用当前窗格所属传输的活动通道计数，通道打开、关闭和掉线时同步更新。克隆成功时跳过 `last_connected_at` 写入，保持最近连接排序准确。
- 克隆失败时在新标签或分屏内显示清晰错误卡片，保留原窗格可用。卡片提供 **`Connect as New Session`**，通过现有建连入口发起一条全新的独立连接。

## 4. UI/UX 规范对齐

统一使用 **`Clone Session`** 命名，副描述说明复用现有 SSH 连接、免重新认证。采用以下四个渐进式入口，沿用 [§1 设计理念](../ui-ux-spec.md#design-principles)与 [§3 渐进式浮层组件](../ui-ux-spec.md#progressive-overlays)。

1. **标签右键菜单**。任意标签通过 `gpui-kit` 的 `ContextMenuExt` / `PopupMenu` 打开菜单。菜单依次展示 `Clone Session`（`Ctrl+Shift+N`，在来源标签右侧打开新克隆标签）、`Clone into Split Right`、`Clone into Split Down`、分割线、`Close Tab`。来源标签未连接时，克隆项呈柔和禁用态。沿用 `Obsidian Slate` 与 `Porcelain Mist` 主题 Token。[§4 色彩 Token](../ui-ux-spec.md#color-tokens)
2. **Command Palette**。通过 `Ctrl+K` 打开命令面板，新增 `Clone Session` 命令项，活动窗格已连接时可用。[§3.1 Command Palette](../ui-ux-spec.md#command-palette)
3. **快捷键**。`Ctrl+Shift+N` 触发 `Clone Session`，使用活动窗格作为来源，在当前标签右侧打开克隆标签。`rssh-terminal` 的按键编码排除此全局快捷键，防止向 PTY 泄漏 `0x0e`。验收后同步快捷键表。[§6 Windows 键盘优先快捷键](../ui-ux-spec.md#windows-keyboard-shortcuts)
4. **智能分屏复用**。活动窗格已连接时，`Ctrl+Shift+D` 向右分屏、`Ctrl+Shift+E` 向下分屏，默认通过 `SshTransport` 打开克隆通道。未连接时沿用现有新建连接行为。[§6 Windows 键盘优先快捷键](../ui-ux-spec.md#windows-keyboard-shortcuts)

仅当当前传输的活动通道数 `> 1` 时，在 `26px` Status Footer 的 `user@host` 旁显示克制的等宽胶囊，例如 `2 ch`。悬停 Tooltip 显示 `2 SSH channels sharing 1 connection`，随通道数更新。单通道时隐藏胶囊。[§2 空间与窗口布局](../ui-ux-spec.md#window-layout) · [§5 字体排版与间距](../ui-ux-spec.md#typography)

## 5. 拆解任务清单（Task Breakdown）

- [x] 拆分 `SshTransport`、`SshChannel` 与传输 Actor，提取主通道和克隆通道共用的 `open_shell_channel`。
- [x] 实现活动通道与在途请求计数、迟到确认关闭、输出背压隔离、断线广播及可区分的通道打开错误。
- [x] 在 `rssh-app` 接入 `PaneSession::connect_cloned`、独立窗格状态、传输通道计数、最近连接排序保护和 `Connect as New Session` 回退。
- [x] 接入标签右键菜单、Command Palette、`Ctrl+Shift+N` 和智能分屏，更新终端按键编码与状态栏复用提示。
- [x] 完成本机回环、GPUI 交互和 Windows x64 构建验证，验收后同步 UI/UX 快捷键表、变更日志和有变化的已知问题，再填写完成记录。

## 6. 验收标准与验证方式（Acceptance Criteria & Verification）

### 本机回环与通道生命周期

- 让本机回环 SSH 服务记录 TCP accept、成功认证、通道打开、PTY 请求和 shell 请求。首次连接走含多阶段 OTP 的认证流程，随后克隆一次。期望为 1 次 TCP 建连、1 次完整认证、2 条独立 session 通道，各成功申请独立 PTY 并启动 shell，克隆期间无额外认证提示。
- 对两条通道分别发送输入并改变 PTY 尺寸，核对输出与 `window-change` 只影响对应通道。暂停一条通道的输出消费并触发积压，验证另一条仍能处理输入、输出及关闭事件。
- 先关闭原通道，验证克隆通道仍能交互，服务端未收到 disconnect。关闭最后一条通道且无在途打开请求后，验证服务端收到一次 disconnect。
- 延迟服务端确认，克隆窗格取消后再确认，验证迟到的新通道收到显式 close。另覆盖最后一条活动通道在打开请求仍在途时关闭的场景，验证断开等待该请求完成或清理。
- 让回环服务端拒绝额外的 session 通道，模拟 `MaxSessions 1`。验证返回可区分的 `ChannelOpenFailure` 原因，原通道仍可输入、接收输出及调整 PTY。
- 强制中断底层传输，验证所有关联窗格都收到 `Disconnected`，等待打开的请求结束，活动通道计数清理。

### GPUI 与人工实测

- 通过 GPUI 窗口回归验证标签右键菜单项顺序、分割线、未连接时的禁用态，以及从非当前标签打开菜单时使用该标签作为克隆来源。验证新克隆标签位于来源标签右侧，两项分屏命令生成正确方向的窗格。
- 验证 `Ctrl+K` 内命令随活动窗格的连接状态可用，且 `Ctrl+Shift+N` 在终端获取焦点时只触发克隆，PTY 收不到 `0x0e`。分别在已连接与未连接窗格使用 `Ctrl+Shift+D` / `Ctrl+Shift+E`，验证复用路径与原有新建连接行为。
- 用两种主题实测右键菜单与 `26px` 状态栏。确认单通道时无胶囊，共享两条通道时显示 `2 ch` 与指定 Tooltip，关闭其中一条后恢复单通道显示。
- 在两个窗格分别输入、改变终端尺寸、滚动、选择文本并发起 ZMODEM 传输，验证各自状态独立。克隆前后核对 `last_connected_at` 与最近连接排序。
- 模拟克隆被拒，确认错误卡片只在新窗格出现。点击 `Connect as New Session`，验证新窗格走独立 TCP 与认证流程，原窗格可继续使用。

### 构建与测试

获批并完成实现后，在通过 `vcvars64.bat` 初始化的 VS x64 环境执行。沿用项目的 toolchain、profile、features、target 与环境配置的 Cargo 产物目录。`where.exe link.exe` 的首项须为 MSVC x64 链接器。受影响包检查与工作区编译须零错误、零告警，定向回归和工作区全量测试须通过。

```bat
where.exe link.exe
cargo check -p rssh-ssh -p rssh-app -p rssh-terminal --locked
cargo test -p rssh-ssh -p rssh-app -p rssh-terminal --locked
cargo build --workspace --locked
cargo test --workspace --locked
cargo build --release --locked -p rssh-app
dumpbin /headers target\release\rssh-app.exe
cargo tree --workspace --locked
```

## 7. 风险与回滚策略（Risks & Mitigations）

- **服务端拒绝多开。** `MaxSessions` 或堡垒机策略可能拒绝新通道。将拒绝限定在新窗格，以错误卡片和显式独立建连入口保留原会话的可用性。
- **关闭与确认交错。** 关闭原窗格或取消打开时，迟到确认可能导致远端通道残留或传输过早断开。由 Actor 统一维护两类计数并关闭迟到通道，用延迟确认的回环用例验证清理。
- **共享连接影响扩大。** 慢窗格可能拖累其他通道，传输掉线则会同时影响关联窗格。隔离各通道输出消费，广播断线并结束在途打开，通过背压和掉线回环用例验证。
- **回滚范围。** 若界面或快捷键回归阻塞发布，撤回克隆菜单项、命令、快捷键和复用提示，并恢复独立建连的分屏行为。若传输层影响既有单会话流程，同步回退 `rssh-ssh` 的传输与通道拆分及应用层接入，恢复原建连路径。按实际发布范围同步 UI/UX 规范、变更日志与有变化的已知问题。

## 8. 完成记录（Completion Log）

- `2026-12-03` 完成。新增 7 项 SSH 本机回环测试，验证一次 TCP 建连和一次多阶段 OTP 认证打开两条独立 PTY 通道，覆盖输出积压与溢出隔离、通道拒绝、迟到确认回收、传输强断广播和最后通道关闭后的协议级 `DISCONNECT`。
- 4 项 Windows 原生 GPUI 回归通过。覆盖右键菜单、标签位置与分屏方向、快捷键和 Command Palette、两种主题的 `26px` 状态栏与悬停提示、独立建连回退、最近连接持久化及窗格级终端和 ZMODEM 状态。`Ctrl+Shift+N` 未向原 PTY 发送 `0x0e`。
- VS 2022 x64 环境下，`where.exe link.exe` 首项为 MSVC `14.38.33130`。受影响包检查和工作区构建均为 0 错误、0 告警。定向测试 90 项通过，工作区默认套件 136 项通过、0 项失败。1 项依赖真实对端的用例默认忽略，已用 WSL OpenSSH 和 `lrzsz 0.12.21rc` 单独通过双向批量传输、文件校验和重连验证。
- 已重新编译 `target\release\rssh-app.exe`。`dumpbin /headers` 确认为 x64 `Windows GUI`。依赖树仅包含 `gpui-pre 0.3.15`，独立 `gpui` 条目为 0。
- 已同步 [UI/UX 规范](../ui-ux-spec.md#windows-keyboard-shortcuts)、[已知问题 SSH-05](../known-issues.md#active-issues) 和 [CHANGELOG](../../CHANGELOG.md#unreleased)。
