# Agent 复用 SSH 传输稳定性优化（P0：SFTP 复用、后台通道限流与断开诊断）

| 元信息 | 值 |
| --- | --- |
| Plan ID | `2026-12-04-ssh-agent-transport-stability` |
| 日期 | `2026-12-04` |
| 状态 | `Completed` |
| 负责人 | Architect (Design & Orchestration) / Codex (Implementation) |
| 关联文档 | [产品愿景](../vision.md) · [UI/UX 规范](../ui-ux-spec.md) · [已知问题](../known-issues.md) |

## 1. 背景与目标（Background & Goals）

实测中，使用本地 ACP Agent 操作远端主机时，频繁出现 `Session disconnected — SSH transport closed: early eof`，且由于 Agent 与交互终端 PTY 共享同一条 SSH/TCP 连接，一旦底层传输被服务端或中间网络设备关闭，终端窗格会连带掉线。

只读根因调研确认了三项被 Agent 显著放大的代码级问题：
1. **每次文件操作都新建并关闭独立 SFTP 通道**：`read_text_file`、`write_text_file`、`list_dir`、`stat` 四处调用均走 `SshTransport::open_sftp()`，高频文件检索在单条连接上制造大量 `channel_open_session` / `sftp` / `CLOSE` 洪峰，并加剧 `russh 0.65.4` 客户端先关通道时的本地 `ChannelRef` 残留。
2. **后台工具通道缺少统一并发上限**：MCP（最高 32 路 HTTP）与 ACP 并发请求无节制涌入 `TransportActor`，可能瞬间推高共享连接上的活跃/在途/待关闭通道数，放大共享事件循环背压并触发服务端/堡垒机断连。
3. **断开原始证据缺失与 TCP socket 参数不足**：`SessionHandler` 沿用默认 `disconnected()` 回调，服务端下发的 `SSH_MSG_DISCONNECT` 原因码与文本会丢失；自建 `TcpStream` 未显式开启 `TCP_NODELAY` 与 Windows TCP Keepalive 间隔，难以区分对端主动断开与静默断链。

**本期（P0）目标**：在不改变交互终端用户体验和认证/主机密钥流程的前提下，于 `rssh-ssh` 与 `rssh-acp` 落实现有共享连接上的三项核心稳定性增强：持久 SFTP 复用、后台通道统一限流（保障 PTY 优先）、结构化断开诊断与 TCP Socket 调优。

## 2. 非目标与边界（Non-Goals）

- **不做 P1 独立 Agent SSH 连接**：本期仍复用窗格已有 `SshTransport`，不新增第二条无 PTY 的 SSH 连接与独立重连流程（留作后续 P1 选项）。
- **不升级或 Fork `russh 0.65.4`**：遵守技术基线锁定版本；上游客户端先关通道的 `ChannelRef` 清理缺陷通过大幅减少 SFTP 开关次数（复用单通道）缓解，并在已知问题中记录边界。
- **不自动重放已发出的写操作或命令**：当 SFTP 通道在操作途中超时或断开时，直接返回错误并淘汰坏通道，由下次调用按需重建，避免截断写入造成重复或损坏。
- 不改动任何界面布局与视觉 Token（断线卡片继续复用既有 `SshEvent::Disconnected(String)` 展示更精准的断开详情）。

## 3. 架构与接口设计（Architecture & Technical Spec）

### 3.1 每条 `SshTransport` 复用单个持久 SFTP 会话（`rssh-ssh/src/session/{sftp.rs,transport.rs}`、`rssh-acp/src/bridge{,.rs,/mcp_tools.rs}`）

- **保留原有独立通道入口**：`SshTransport::open_sftp()` 与 `open_sftp_with_timeout(Duration)` 保持原语义不变，确保既有测试和独立调用方 100% 兼容。
- **新增共享 SFTP 管理器（`SharedSftp`）**：
  - 挂载在 `SshTransport` 内部（`Arc<SharedSftp>`），内部由串行操作锁与缓存状态组成，缓存项记录唯一单调 `instance_id: u64`、`Arc<RemoteFs>` 与最近活跃时间。
  - 在 `SshTransport` 上暴露共享文件操作入口（或统一 `run_shared_sftp` / 四个便捷方法 `sftp_read_text_file`、`sftp_write_text_file`、`sftp_list_dir`、`sftp_stat`），将 `rssh-acp` 的四处生产调用全部迁移至共享入口：
    - `crates/rssh-acp/src/bridge.rs`（读文件、写文件）
    - `crates/rssh-acp/src/bridge/mcp_tools.rs`（`rssh_list_dir`、`rssh_stat`）
- **懒初始化、健康判定与安全淘汰**：
  - 首次操作时按需建立单个 `RemoteFs`（走后台通道限流），握手成功后写入缓存；同一传输同时最多存在一个初始化流程。
  - **业务错误保留复用**：普通远端文件状态错误（如 `NoSuchFile`、`PermissionDenied`、路径校验、UTF-8 解码错误等）在文件/目录句柄 `CLOSE` 成功的前提下，保留当前 SFTP 实例继续复用。
  - **致命/脏通道同步淘汰**：若操作超时、Future 被取消（Drop）、句柄 `CLOSE` 失败（须独立判定，不得被主错误或父目录补查遮蔽）、通道关闭（`ChannelClosed`）、输入积压（`SftpBacklog`）、传输断开（`TransportClosed`）或协议/I/O 异常，必须在释放操作锁前按 `instance_id` 同步标记并移除该实例（防止旧 worker 误清新建实例），后台关闭沿用现有 worker。
- **空闲回收与终端退出不泄漏连接**：
  - 共享 SFTP 空闲超过 `60s`（测试可配置）无操作时自动回收关闭。
  - 当所有交互 PTY 通道与非缓存后台通道全部归零（无活动操作且无在途打开）时，`TransportActor` 立即调用 `evict_if_idle()` 关闭空闲共享 SFTP，确保最后一个终端标签关闭后 SSH 连接正常退出，不留僵尸连接。

### 3.2 后台通道统一并发限流（`rssh-ssh/src/session/transport.rs`）

- **隔离交互通道与后台通道**：
  - 交互 PTY 与 Clone Session（`OpenRequest::Shell`）**不消耗后台名额**，直接进入 `TransportActor`，绝不被 Agent 并发队列阻塞或饿死。
  - 后台通道（`Exec` 与 `Sftp`）受每条 `SshTransport` 独立的 `tokio::sync::Semaphore` 约束，默认并发上限 **`DEFAULT_MAX_BACKGROUND_CHANNELS = 4`**（测试可配置，如 1 或 2），为交互 PTY 与 Clone 会话留足 OpenSSH `MaxSessions`（默认 10）余量。
- **RAII 名额全生命周期管理与防死锁**：
  - 等待后台名额计入调用方的原始绝对 `deadline`，并与传输断开信号竞争（`tokio::select!`）：排队期间取消或超时立即撤销等待；传输断开则统一唤醒并返回结构化 `SshError::TransportClosed(reason)`。
  - 为避免上限较低（尤其是 `limit == 1`）时被空闲缓存 SFTP 永久占坑：当后台 `Exec` 请求需要排队等待名额（`try_acquire` 失败）时，立即尝试 `shared_sftp.evict_if_idle()` 主动让出空闲 SFTP 名额。
  - 拿到名额后封装为 `BackgroundPermit`（持有 `OwnedSemaphorePermit`），随请求移交至 `channel_open_session` 在途 Future 及通道 worker：
    - 服务端拒绝打开：立即释放名额；
    - 调用方在打开途中取消：由迟到确认清理任务继续持有名额直到迟到通道完成本地关闭；
    - 正常通道：由对应 worker 在有界关闭收尾后释放名额。

### 3.3 结构化断开诊断与 TCP Socket 调优（`rssh-ssh/src/session.rs`、`transport.rs`、`Cargo.toml`）

- **覆写 `SessionHandler::disconnected`**：
  - 在 `SessionHandler` 中实现 `russh::client::Handler::disconnected(&mut self, reason: DisconnectReason<anyhow::Error>)`，通过非阻塞共享槽位（`Arc<Mutex<Option<String>>>` 或结构化枚举）记录原始断开原因：
    - `DisconnectReason::ReceivedDisconnect(info)`：格式化保留对端 `reason_code` 与 `message`（例如 `Remote disconnected (ByApplication): ...`），并打印 `tracing::warn!`（携带 `transport_id`）。
    - `DisconnectReason::Error(err)`：保留精确底层错误分类（TCP `early eof`、保活超时、I/O 错误、协议错误等）并继续返回 `Err(err)`。
  - 保留原有 `Handle` join 结果回退，覆盖未触发 `disconnected` 回调的早期握手/流关闭失败。
  - 将同一份结构化断开原因一致地广播给 `SshEvent::Disconnected(String)`、正在排队等待名额的请求、活跃 worker 及后续所有返回 `SshError::TransportClosed(String)` 的调用。
  - 补充带 `transport_id` 的 `tracing::debug!` / `warn!` 关键事件日志（通道打开、确认、拒绝、关闭、SFTP 复用/淘汰、名额等待、断连）。
- **TCP Socket 参数调优**：
  - 在 `crates/rssh-ssh/src/session.rs` 建连路径传入 `client::connect_stream` 之前：
    - 显式调用 `stream.set_nodelay(true)` 降低交互与小包 SFTP/SSH 控制包延迟。
    - 直接声明已在 `Cargo.lock` 锁定的 `socket2`（`0.6.5`），当 Profile 未禁用保活（`keepalive_secs > 0`）时通过 `socket2::SockRef::from(&stream).set_tcp_keepalive(...)` 配置跨平台/Windows TCP Keepalive（空闲探测时间与 Profile 保活间隔对齐，默认 `30s`、重试探测间隔 `10s`），降低中间 NAT/防火墙静默剪断 TCP 的概率。

## 4. UI/UX 规范对齐

本期聚焦传输层与 ACP 桥接层稳定性，不变更 [UI/UX 规范](../ui-ux-spec.md) 的视觉 Token 与布局；终端断线卡片（`terminal_view.rs`）继续消费 `SshEvent::Disconnected(String)`，在服务端返回 `SSH_MSG_DISCONNECT` 时可向用户展示更清晰的远端断开原因而非笼统的通用提示。

## 5. 拆解任务清单（Task Breakdown）

- [x] **阶段 1：结构化断开诊断与 TCP Socket 参数调优**
  - 在 `crates/rssh-ssh/Cargo.toml` 引入已锁定版本的 `socket2`。
  - 在 `crates/rssh-ssh/src/session.rs` 实现 `SessionHandler::disconnected` 原因捕获、建连 `TCP_NODELAY` 与 Windows/跨平台 TCP Keepalive 设置。
  - 在 `transport.rs` 统一广播和返回结构化断开原因，补充 `transport_id` 关键生命周期日志。
- [x] **阶段 2：后台通道统一并发限流**
  - 在 `transport.rs` 引入后台 `Semaphore` + `BackgroundPermit`（默认上限 `4`，测试可配置），隔离 `Shell`/Clone 与 `Exec`/`Sftp`，处理排队超时、取消与断连唤醒。
- [x] **阶段 3：持久 SFTP 复用与安全淘汰重建**
  - 在 `rssh-ssh/src/session/sftp.rs` 细化致命/句柄清理错误判定（确保 `CLOSE` 失败不被遮蔽）并实现 `SharedSftp`（`instance_id` 淘汰、空闲回收、与 `TransportActor` 无 PTY 退出联动及 `evict_if_idle` 让出名额）。
  - 在 `crates/rssh-acp/src/bridge.rs` 与 `mcp_tools.rs` 将四处文件工具迁移到共享 SFTP 入口。
- [x] **阶段 4：回归与新增测试、文档同步**
  - 在 `crates/rssh-ssh` 补充单元测试/回环集成测试：连续多轮文件操作复用同一条 SFTP 通道（校验服务端收到的 SFTP 通道打开次数为 1）、业务错误保留复用、超时/取消/坏通道淘汰后自动重建、后台并发限流不阻塞 PTY 且 `limit=1` 时空闲 SFTP 主动让位、关闭最后 PTY 自动回收空闲 SFTP、`SSH_MSG_DISCONNECT` 结构化原因透传。
  - 运行 `rssh-ssh`、`rssh-acp`、`rssh-app` 相关检查与测试。
  - 更新 `docs/known-issues.md`（补充 `SSH-05` 缓解进展）、`CHANGELOG.md` 与本计划完成记录。

## 6. 验收标准与验证方式（Acceptance Criteria & Verification）

1. **SFTP 通道复用**：Agent 连续执行多次读/写/列目录/stat 操作时，底层仅打开 1 条 SFTP SSH 通道；遇到 `NoSuchFile` 等普通业务错误后继续复用；遇到超时、取消或通道断开后自动淘汰并在下次调用干净重建。
2. **后台通道限流与 PTY 优先**：高并发 `exec`/文件请求排队在默认 `4` 个后台名额内，排队取消或超时按期返回且不泄漏名额；后台满载时交互 PTY 与 Clone Session 仍可立即打开；关闭最后一个 PTY 后空闲缓存 SFTP 自动回收，连接干净关闭。
3. **结构化断开原因与 TCP 调优**：对端发送 `SSH_MSG_DISCONNECT` 时，断线原因保留远端断开码与说明；TCP Socket 正确设置 `TCP_NODELAY` 与 Keepalive。
4. **构建与自动化测试（在 VS x64 Developer 环境执行）**：
   - `cargo check -p rssh-ssh -p rssh-acp -p rssh-app` 零错误、零新增告警。
   - `cargo test -p rssh-ssh` 全部通过（含新增复用、淘汰重建、限流与断开原因回环测试）。
   - `cargo test -p rssh-acp` 全部通过。
   - `cargo test -p rssh-app --bin rssh-app -- --skip window_tests` 全部通过。

## 7. 风险与回滚策略（Risks & Mitigations）

| 风险 | 影响 | 缓解措施 |
| --- | --- | --- |
| 缓存空闲 SFTP 占用 `live_channels` 阻止最后 PTY 关闭后断开连接 | 产生多余后台连接残留 | 在 `TransportActor` 检测到仅余空闲缓存 SFTP 且无活动 PTY/后台操作时主动调用 `evict_if_idle()`，并辅以 60s 空闲超时回收，使用回环测试显式验证。 |
| 后台限流上限为 1 或较小时，空闲缓存 SFTP 阻塞后续 `exec` | 命令执行意外超时 | `Exec` 请求获取名额前若 `try_acquire` 失败，主动触发 `evict_if_idle()` 释放空闲 SFTP 通道，并用 `limit = 1` 用例覆盖。 |
| SFTP 错误分类不准导致坏通道继续复用或好通道频繁重建 | 读到脏状态或复用率下降 | 明确区分业务 `StatusCode`（句柄关闭成功则保留）与 `CLOSE` 失败/超时/取消/IO/协议异常（同步按 `instance_id` 淘汰）。 |
| 上游 `russh 0.65.4` 客户端先关通道残留 `ChannelRef` 未彻底消除 | 极端长连接下仍有缓慢累积 | SFTP 复用已消除最频繁的客户端主动关闭路径；后续若需彻底隔离可在 P1 引入独立 Agent SSH 传输或待升级已修复版本。 |

## 8. 完成记录（Completion Log）

- 完成日期为 `2026-12-04`。
- 通过 `vcvars64.bat` 初始化 VS 2026 x64 开发者环境，确认 MSVC `14.51.36231` 的 `link.exe` 优先于 Git 的链接器，并复用环境配置的 Cargo 产物目录。`cargo check -p rssh-ssh -p rssh-acp -p rssh-app` 零错误、零告警。
- 全量回归共通过 **127 项**，失败 0 项。
  - `cargo test -p rssh-ssh` 通过 67 项，含新增 15 项回环测试。
  - `cargo test -p rssh-acp` 通过 34 项，含 25 项单元测试和 9 项端到端测试。1 项需要本机 DeepSeek Harness 配置的既有用例标记为忽略。
  - `cargo test -p rssh-app --bin rssh-app -- --skip window_tests` 通过 26 项，忽略 1 项需要 OpenSSH/lrzsz 的既有用例，按命令过滤 18 项窗口测试。
- 新增回环覆盖 SFTP 复用与淘汰重建、后台名额的排队与释放、PTY 优先、空闲回收、最后一个 PTY 退出及断开原因透传。回归修正了快速 Exec 交付打开结果后传输立即空闲关闭的竞态，调用方现在仍能取得已交付的结果。`cargo test -p rssh-ssh transport_stability_tests` 单独复验通过 15 项。
- 持久 SFTP、后台限流和断开诊断的发布记录见 [CHANGELOG 的 Unreleased](../../CHANGELOG.md#unreleased)。
