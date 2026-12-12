# SSH/Agent 传输诊断落盘与通道竞态修复

| 元信息 | 值 |
| --- | --- |
| Plan ID | `2026-12-09-ssh-agent-diagnostics-and-channel-races` |
| 日期 | `2026-12-09` |
| 状态 | `Completed` |
| 负责人 | Architect (Design & Orchestration) / Codex (Implementation) |
| 关联文档 | [产品愿景](../vision.md) · [UI/UX 规范](../ui-ux-spec.md) · [已知问题](../known-issues.md) |

## 1. 背景与目标（Background & Goals）

在 P0 传输稳定性优化（`99bf19a`）上线后，用户实测使用本地 ACP Agent 期间仍会出现交互终端与 Agent 同时掉线，终端提示 `Session disconnected — SSH transport closed: early eof`，且触发时机怀疑与 Agent 长时间思考/等待或空闲期有关。

两轮源码与依赖深度审计确认了以下现状：
1. **缺少断连现场证据**：`rssh-app` 默认无落盘日志（未设置 `RUST_LOG` 时仅输出 `ERROR` 到 stderr），且 `russh 0.65.4` 收到 `SSH_MSG_DISCONNECT` 后在进入 `Handler::disconnected()` 前会执行写端 `shutdown().await?`，一旦写端失败或 TCP 被对端/中间链路提前 `FIN`，底层原因与断连前 30s 保活 / 60s SFTP 空闲回收 / 通道并发序列均无据可查。
2. **存在若干已确认的通道生命周期与诊断竞态**：
   - SFTP 通道在最后一帧有效数据后紧跟远端 EOF 时，操作收尾可能被 `ChannelClosed` 遮蔽有效回复；
   - 最后一个 PTY 关闭与等待共享 SFTP 串行锁的请求之间存在空闲关停竞态；
   - `close` 收尾共享 2s 预算导致 `eof()` 超时后跳过 `close()`，且被取消/超时的 `channel_open_session` 若对端永不回复会长期占满后台名额；
   - 断开原因在 `PaneSession`、`Bridge`、`MCP` 与 `AgentSession` 跨层传播时可能被 `last_error`、`401` 或 `Inactive` 覆盖。

**本期目标**：
1. 落地零新增第三方依赖、字段白名单脱敏、带大小轮转的本地 SSH/Agent 传输诊断日志（含 TCP 流级 I/O 时间观测与每连接事件环快照），确保下一次真实 `early eof` 发生时完整留存断连前后时间线证据。
2. 修复上述已确认的 SFTP/通道关闭/迟到 Open/跨层诊断丢失缺陷，补齐对应回环与集成回归测试。

## 2. 非目标与边界（Non-Goals）

- **本期暂不实施 P1 独立 Agent SSH 连接**：待捕获一次真实断连日志、明确断链触发方（对端 `sshd`、堡垒机/代理、NAT/防火墙空闲剪断、Keepalive 还是 60s SFTP 回收触发）后，再决定实施 P1 隔离或针对性参数治理。
- **不升级或 Fork `russh 0.65.4`**：严格遵循锁定技术基线，不新增外部日志轮转依赖（仅复用标准库与已锁定的 `dirs 6.0.0`、`tracing`）。
- **不自动重放已发出的远端命令或文件写入**：保持写操作与命令执行幂等安全边界，仅在诊断与通道清理上加固。
- **不调整 UI 视觉基线与布局**：不新增工具栏、弹窗或独立日志面板，仅复用现有折叠诊断区域与既有复制/定位能力。

## 3. 架构与接口设计（Architecture & Technical Spec）

### 3.1 本地诊断日志目录与有界轮转写入器（`rssh-config`、`rssh-app`）

- **日志目录约定（`crates/rssh-config/src/store.rs`）**：
  - 新增本地日志目录解析函数，使用已锁定的 `dirs::data_local_dir()?.join("rssh").join("logs")`（Windows 默认 `%LOCALAPPDATA%\rssh\logs`），避免诊断日志写入 Roaming `%APPDATA%` 触发漫游同步；保留配置目录回退兜底。
- **零依赖有界轮转写入器（独立于 `RUST_LOG` 过滤器）**：
  - 新建结构化诊断日志写入器（输出 JSONL 文件 `rssh-transport-diag.log`）：
    - 使用标准库有界通道（容量 `256` 条）+ 独立后台写线程 + `BufWriter`，写入端非阻塞 `try_send`，绝不阻塞 GPUI 主线程或 Tokio SSH 事件循环；队列溢出时递增原子丢弃计数并在后续记录中汇报。
    - 按字节大小轮转：单文件上限 `2 MiB`，最多保留 `4` 个历史文件（总上限约 `10 MiB`）；多实例并发写入采用追加写并对轮转失败做降级容错，初始化目录/文件失败通过现有启动告警路径提示，不阻断应用启动。
- **严格字段白名单与脱敏**：
  - 仅落盘显式白名单元数据：时间戳（UTC 与连接内单调毫秒）、`transport_id`、`pane_generation`、`agent_run_id`、对端协议版本与可识别软件家族（限长清洗后的 `remote_sshid`）、协商算法与主机密钥算法、Profile Keepalive 配置与 TCP Keepalive 设置结果、TCP I/O 聚合统计与时间差、通道类型/ID/名额计数/状态事件、Agent 阶段状态（`idle` / `waiting_model` / `waiting_approval` / `running_tool`）、结构化断开分类与脱敏错误类型。
  - **严禁落盘**：命令文本、终端 PTY 输出、用户输入/Prompt、原始 Agent stderr、MCP 请求/响应体、文件路径内容、凭据/密钥及未脱敏自由文本。不将 `russh` 原始 `DEBUG/TRACE` 日志直接接入文件 writer。

### 3.2 TCP 流观测器与每连接事件环快照（`rssh-ssh`）

- **TCP 流级 I/O 观测器（`ObservedTcpStream`）**：
  - 在 `crates/rssh-ssh/src/session.rs` 调用 `russh::client::connect_stream` 前，用轻量 `ObservedTcpStream` 包装 `TcpStream`（透传 `AsyncRead` / `AsyncWrite`）：
    - 原子记录建连时间、最后一次成功 TCP 读/写单调时间（可清晰反映 30s SSH Keepalive 收发节奏与静默时长）、累计读写字节与次数、首次读到 `0` 字节（TCP `FIN`）的时间戳，以及最近读写 `io::ErrorKind`。
- **每连接有界事件环（`TransportTimeline`，容量 `128`）**：
  - 由 `SessionHandler`（新增 `kex_done` 与 `check_server_key` 观测）与 `TransportActor`、`SharedSftp` 共享，低开销记录：
    - KEX 完成（初次/重协商）与清洗后的 `remote_sshid`；
    - 通道打开请求、确认、拒绝（保留 `CHANNEL_OPEN_FAILURE` 原因码与清洗后分类）、取消、超时；
    - `SharedSftp` 创建、复用、淘汰原因（`idle_60s` / `permit_yield` / `channel_closed` / `timeout` / `io_error`）；
    - `ChannelEof` / `ChannelClose`（区分对端发起与本机发起，记录本机入队/失败/超时）；
    - 后台名额与活动通道计数变化；高频数据事件仅做字节与时间戳聚合，不逐帧写入环缓冲。
- **双路径断连一次性快照**：
  - 在传输结束时统一汇聚 `Handler::disconnected()` 回调原因与 `Handle` join 错误回退结果（覆盖 `russh` 在调用 `disconnected` 前执行写端 `shutdown().await?` 失败导致回调缺席的路径），生成包含以下字段的完整断连快照并落盘：
    - 断连分类（`ReceivedDisconnect` / `TcpEof` / `TcpError` / `KeepaliveTimeout` / `JoinFallback` 等）与错误摘要；
    - 连接存活总时长、`since_last_tcp_tx_ms`、`since_last_tcp_rx_ms`、`saw_tcp_eof` 及 `tcp_eof_delta_ms`；
    - 断连瞬间的活动 PTY/Exec/SFTP 计数、后台名额占用及事件环最近轨迹。

### 3.3 已确认的通道生命周期竞态修复（`rssh-ssh`）

- **a) SFTP 最后一帧有效回复不被 EOF 遮蔽（`crates/rssh-ssh/src/session/sftp.rs`）**：
  - 调整 `pump_packets()`、`run_sftp()`、`SftpStream::poll_read()` 与 `RemoteFs::run()`：收到普通远端 `ChannelMsg::Eof`/`Close` 时先关闭入站投递端，让 SFTP 解码器在有界时限内排空已入队字节后再发布 `ChannelClosed`；若在途操作已解码出完整有效响应，优先交付结果，截断帧仍返回通道错误并同步淘汰实例。
- **b) 最后 PTY 退出与排队共享 SFTP 竞态（`crates/rssh-ssh/src/session/sftp.rs`、`transport.rs`）**：
  - 在 `SharedSftp::run()` 等待 `operations.lock()` **之前**登记独立的 RAII 共享 SFTP 使用意图计数（`shared_sftp_intents`，不占用后台 `Semaphore`，并与 `background_admissions` 区分，保持 `limit == 1` 下独立 SFTP/Exec 触发空闲缓存让位的能力）。
  - `TransportActor::stop_if_idle()` 将 `shared_sftp_intents == 0` 纳入空闲关闭与缓存回收前置条件；当最后一个使用意图释放时唤醒 `TransportActor`，确保最后 PTY 已关后连接仍能及时收尾。
- **c) Close 独立预算与迟到 Open 有界管理（`crates/rssh-ssh/src/session/transport.rs`、`exec.rs`、`sftp.rs`）**：
  - 统一 `serve_sftp()`、PTY `close_channel()` 与 Exec 收尾关闭逻辑：`eof()` 设为尽力发送的独立短预算（如 `500ms`），无论其是否超时或失败，都保留独立有界预算（如 `1500ms`）执行 `close()`，并在事件环分别记录入队、失败与超时结果。
  - `confirm_open()` 在调用方取消/超时后仅等待有界宽限期（如 `5s`），超期后移入有上限的待清理跟踪集合（上限与 `max_background_channels` 对齐）；对端后续若返回确认仍显式关闭并释放计数，若待清理集合已满则新后台请求立即返回明确的通道待清理饱和错误而非无限期阻塞；最后 PTY 退出时允许整条传输正常关闭收尾。

### 3.4 跨层断开诊断保留与既有 UI 复用（`rssh-acp`、`rssh-app`）

- **窗格级断开原因与 `TransportId` 保留（`crates/rssh-app/src/session_manager.rs`、`main.rs`）**：
  - 建连成功时即按当前窗格 `generation` 保存 `TransportId` 与连接诊断句柄（避免离开 `Connected` 状态后无法反查）。
  - 在 `PaneSession` 中将当前 generation 的结构化断开原因与普通 `last_error` 分离存储，防止早先非致命错误遮蔽 `SSH transport closed` / `Remote disconnected`；正确处理 `Phase(Disconnected)` 与断开原因乱序到达。
- **ACP / Bridge / MCP 断开证据保留（`crates/rssh-acp/src/bridge.rs`、`mcp.rs`、`session.rs`、`crates/rssh-app/src/agent_session.rs`）**：
  - `Bridge::complete()` 在调用 `invalidate()` 前先记录 `TransportClosed` 原因并写入关联 `transport_id` + `run_id` 的诊断事件。
  - `mcp.rs` 在保持原有鉴权校验与旧轮次隔离的前提下，允许已通过鉴权的在途请求收到固定的脱敏传输关闭错误（不再被简单替换为误导性的 `401`）；原生 ACP `dispatch_request()` 在降级为 `Inactive` 前优先留存本地诊断记录，通道可写时再尽力回传。
  - `AgentSession::close()` 之后的延迟清理诊断按旧 `run_id` 落盘，不污染新启动 run 的界面状态。
- **复用既有抽屉诊断入口（`crates/rssh-app/src/agent_drawer.rs`）**：
  - 不改变现有折叠诊断卡（`agent_diagnostics()`）的视觉样式与布局，仅在既有可选中文本/操作区域补充展示关联的 `TransportId`、最近脱敏断连摘要与本地诊断日志文件路径，复用既有 `timeline_copy_button()` / `copy_path()` / `reveal_path()` 能力方便一键定位或复制。

## 4. UI/UX 规范对齐

严格遵循 [UI/UX 规范](../ui-ux-spec.md) 的低噪音表面与渐进式披露原则：
- 不修改任何颜色 Token、字体阶梯、间距、边框或头部工具栏密度；
- 终端断线卡片（`terminal_view.rs`）保持现有结构，仅受益于 `PaneSession` 不再被旧 `last_error` 覆盖，更准确展示断开原因；
- 新增诊断元数据与日志路径仅放在 Agent 抽屉既有折叠诊断卡片（`agent_diagnostics()`）内部，默认折叠，按需展开查看或复制。

## 5. 拆解任务清单（Task Breakdown）

- [x] **阶段 1：诊断日志基础设施与路径约定（`rssh-config`、`rssh-ssh`）**
  - 在 `rssh-config` 新增本地日志目录函数（`data_local_dir/rssh/logs`）及单测。
  - 实现零外部依赖的字段白名单、有界队列、按字节轮转诊断写入器（含溢出统计与降级容错）及单测。
- [x] **阶段 2：TCP 流观测器、事件环与断连快照（`rssh-ssh`）**
  - 实现 `ObservedTcpStream` 并接入 `session.rs` 建连路径。
  - 在 `SessionHandler`、`TransportActor`、`SharedSftp` 接入 `TransportTimeline` 事件环与双路径（回调 + join 回退）断连快照落盘。
- [x] **阶段 3：通道生命周期竞态修复（`rssh-ssh`）**
  - 修复 SFTP 最后一帧紧跟 EOF 被 `ChannelClosed` 覆盖问题。
  - 引入 `shared_sftp_intents` RAII 守卫，修复最后 PTY 退出与排队 SFTP 的竞态。
  - 统一 `eof()` / `close()` 独立预算，为取消后的 `confirm_open()` 增加有界宽限与待清理上限控制。
- [x] **阶段 4：跨层诊断保留、回归测试与文档同步（`rssh-acp`、`rssh-app`、`docs/`）**
  - 修复 `PaneSession`、`Bridge`、`mcp.rs`、`session.rs`、`AgentSession` 断开原因丢失问题，并在既有 `agent_diagnostics()` 折叠卡中暴露脱敏摘要与日志路径。
  - 补充回环与集成回归测试（覆盖裸 TCP EOF 快照、显式 `SSH_MSG_DISCONNECT` 与仅 SFTP 60s 回收区分、完整/分片/截断帧紧跟 EOF、最后 PTY 与排队 SFTP 竞态、关闭预算、迟到 Open 有界管理、MCP/Bridge 断连透传与旧 run 隔离）。
  - 在 VS x64 环境执行全量相关检查与测试，验收通过后更新本计划状态、`CHANGELOG.md` 与 `docs/known-issues.md`。

## 6. 验收标准与验证方式（Acceptance Criteria & Verification）

1. **持久化诊断日志可用且安全**：
   - 应用启动后默认在本地日志目录（Windows：`%LOCALAPPDATA%\rssh\logs\rssh-transport-diag.log`）生成诊断日志，不依赖手动设置 `RUST_LOG`；
   - 轮转按单文件 `2 MiB` / 最多 `4` 份生效，队列满时非阻塞丢弃并计数；
   - 落盘内容严格符合白名单，不含命令文本、终端输出、Prompt、原始 stderr、文件内容与凭据。
2. **三类传输事件在快照中可明确区分**：
   - 回环测试验证：服务端显式 `SSH_MSG_DISCONNECT`、裸 TCP `FIN`（`early eof`）以及仅 `SharedSftp` 空闲 60s 回收三种场景在快照中字段清晰可区分，且保留 `since_last_tcp_tx_ms` / `since_last_tcp_rx_ms` / `saw_tcp_eof` 与事件环轨迹。
3. **四类已确认缺陷全部通过自动化回归**：
   - SFTP 完整帧/分片帧紧跟远端 EOF 正常交付结果，截断帧仍报错并淘汰通道；
   - 最后 PTY 关闭时，已排队等待共享 SFTP 串行锁的请求顺利完成，随后连接空闲关闭；排队者取消后同样及时回收；
   - `eof()` 阻塞/超时不阻止 `close()` 在独立预算内尝试；无回复的已取消 `Open` 达到上限后不再无限泄漏且给出明确错误；
   - 终端断连卡片与 Agent 抽屉保留完整断开原因，不再被历史 `last_error` 或 MCP `401` 掩盖。
4. **构建与自动化测试（通过 `vcvars64.bat` 初始化的 VS x64 开发者环境，沿用环境 Cargo 产物目录）**：
   - `cargo check -p rssh-config -p rssh-ssh -p rssh-acp -p rssh-app --locked` 零错误、零新增告警；
   - `cargo test -p rssh-config --locked` 全部通过；
   - `cargo test -p rssh-ssh --locked` 全部通过；
   - `cargo test -p rssh-acp --locked` 全部通过；
   - `cargo test -p rssh-app --locked --bin rssh-app` 全部通过。
5. **人工复现与下一阶段衔接**：
   - 验收构建完成后，用户按日常方式使用 Agent 复现一次 `early eof`，从 Agent 抽屉既有诊断折叠卡或 `%LOCALAPPDATA%\rssh\logs\rssh-transport-diag.log` 提取对应 `transport_id` 的断连快照，即可精确定位远端/中间链路/保活/通道侧真实诱因并实施针对性根治。

## 7. 风险与回滚策略（Risks & Mitigations）

| 风险 | 影响 | 缓解措施 |
| --- | --- | --- |
| 诊断日志写入阻塞事件循环或占用过多磁盘 | 终端卡顿或磁盘增长 | 固定容量非阻塞 `try_send` 通道 + 独立写线程 + 单文件 `2 MiB` / 最多 `4` 份硬轮转上限；高频数据仅聚合统计，不逐包落盘。 |
| 脱敏遗漏导致敏感信息写入本地磁盘 | 隐私或凭据泄露 | 采用严格结构化字段白名单（仅枚举/数值/清洗后标识），不把 `russh` 原始 trace 或命令/stderr 自由文本写入文件，并用单元测试断言敏感串不出现。 |
| `shared_sftp_intents` 释放漏唤醒或阻塞 `limit == 1` 让位 | 连接延迟退出或低并发下阻塞 | 使用 RAII Drop 守卫在释放归零时强制通知 actor；将共享 SFTP 意图与普通后台 admission 严格分离，并用回环测试覆盖 `limit == 1` 与排队取消场景。 |
| 迟到 Open 待清理上限过小导致正常慢链路误报 | 慢网环境下后台请求提前失败 | 仅在调用方取消/超时且宽限期（`5s`）仍未收到对端确认时计入待清理集合，并在收到迟到确认关闭后立即回收名额。 |
| 多实例同时轮转日志文件产生竞争 | 轮转重命名偶发失败 | 轮转失败降级继续追加写入或跳过本次轮转并记录告警，绝不 panic 或影响主业务。 |

**回滚策略**：改动限定于诊断落盘模块、通道收尾/计数逻辑与跨层错误透传，不改协议与持久化配置格式；如有异常可按独立提交粒度直接回退，无数据迁移兼容风险。

## 8. 完成记录（Completion Log）

- `2026-12-09` 完成 Wave 1（阶段 1–3）。诊断快照通过 `SshTransport::diagnostics()` 关联连接，应用启动初始化与跨层诊断展示在阶段 4 接入。
- Wave 1 在 `vcvars64.bat` 初始化的 VS x64 环境通过 `cargo check -p rssh-config -p rssh-ssh -p rssh-acp -p rssh-app --locked`，零错误、零告警。`cargo test -p rssh-config --locked` 通过 33 项，`cargo test -p rssh-ssh --locked` 通过 82 项。
- `SharedSftp` 空闲回收测试以 250 ms 验证生产环境 60 秒的同一回收路径，并验证 PTY 保持连接时尚未生成断连快照。
- 完成日期为 `2026-12-09`。
- 最终验收在 `vcvars64.bat` 初始化的 VS x64 环境执行，沿用环境配置的 Cargo 产物目录。
  - `cargo check -p rssh-config -p rssh-ssh -p rssh-acp -p rssh-app --locked` 通过，0 错误、0 告警。
  - `cargo test -p rssh-config --locked` 通过 37/37 项，`cargo test -p rssh-ssh --locked` 通过 87/87 项。
  - `cargo test -p rssh-acp --locked` 通过 40/40 项（29 个单测、11 个集成测试），1 项真实 DSH 测试忽略。
  - `cargo test -p rssh-app --locked --bin rssh-app -- --skip clipboard_station` 的过滤参数匹配 0 项。43 项通过，1 项 OpenSSH/`lrzsz` 测试忽略，6 项既有剪贴板测试在非交互 Windows 会话打开隔离剪贴板时遇到 `OpenClipboard` 错误 5。按测试名排除这 6 项后补跑通过 43/43 项，1 项 OpenSSH/`lrzsz` 测试仍忽略。
- 独立 Code Review 提出的 5 项 Major 与 4 项 Minor 均已修复并验证，独立复审通过（0 Blocker、0 Major）。
- 本期变更已记录在 [CHANGELOG · Unreleased](../../CHANGELOG.md#unreleased)。
