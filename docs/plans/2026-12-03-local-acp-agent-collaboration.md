# 本机 ACP Agent 协作

| 元信息 | 值 |
| --- | --- |
| Plan ID | `2026-12-03-local-acp-agent-collaboration` |
| 日期 | `2026-12-03` |
| 状态 | `Completed` |
| 负责人 | 架构师（Orchestrator） + Codex 执行子 Agent |
| 关联文档 | [产品愿景](../vision.md) · [UI/UX 规范](../ui-ux-spec.md) · [已知问题](../known-issues.md) |

## 1. 背景与目标（Background & Goals）

用户连接 SSH 主机后，可以在 RSSH 中请本机 AI Agent 分析终端输出、查看远端文件，并在审批后执行诊断命令或写入文件。RSSH 作为 ACP（Agent Client Protocol v1）客户端，通过本机标准输入输出连接 DeepSeek Harness（`dsh --profile acp`）、Codex（`codex-acp`）、Claude Code（`claude-agent-acp`）或自定义 ACP v1 Agent。所有远端操作复用当前窗格已认证的 SSH 连接，SSH 目标服务器无需部署 Agent 或桥接服务。

## 2. 非目标与边界（Non-Goals）

- 本期交付本机 Agent 与单个已连接窗格的协作。远端部署 Agent、SSHFS/FUSE 挂载及多主机并行 Agent 编排均超出本期范围。
- RSSH 侧的对话历史仅保留在当前会话内。跨会话历史持久化、`session/load` 和 `session/resume` 留作 Phase 2。
- 历史、工具、审批与暂存内容均以所绑定的 SSH 窗格为作用范围。远端操作受现有 SSH 账号权限及服务端通道、子系统策略约束。
- ACP、SSH 和 SFTP 层沿用跨平台 Rust 接口，本期在 Windows x64 完成进程启动、构建及交互验收。计划经用户明确确认后进入开发。

## 3. 架构与接口设计（Architecture & Technical Spec）

### `rssh-acp` 的客户端与双通道桥接

- 新增 `rssh-acp` crate，基于 `agent-client-protocol 5.6.1`（`agent-client-protocol-schema 1.22.0`）和 `tokio-util::compat` 实现 ACP v1 客户端。以子进程 stdin/stdout 传输 ACP JSON-RPC，单独采集 stderr 到有界环形日志。Windows 解析 `.cmd`、`.bat` 和 `.exe`，按可执行类型传递参数，并使用 `CREATE_NO_WINDOW` 和进程树管理处理取消、超时及退出。
- 根据前置实测与源码核实，`codex-acp v2.13.0`、`claude-agent-acp v0.114.0` 和 `dsh 0.1.5-rc.1` 默认使用内置工具，常规工具调用不会主动回调 ACP `fs/*` 或 `terminal/*`。三个已核实版本均支持通过 `session/new.mcpServers` 接入 Streamable HTTP。Claude Code 适配器切换到内置工具的背景见 PR #316。[Codex ACP v2.13.0](https://github.com/agentclientprotocol/codex-acp/releases/tag/v2.13.0) · [Claude Agent ACP PR #316](https://github.com/agentclientprotocol/claude-agent-acp/pull/316) · [DeepSeek Harness 0.1.5-rc.1](https://github.com/deepseek-ai/deepseek-harness/releases/tag/dsh-v0.1.5-rc.1)
- **主通道。** `initialize` 协商 ACP v1 与 `mcpCapabilities.http`。Agent 声明 HTTP 能力时，RSSH 启动进程内轻量 Streamable HTTP MCP Server，仅绑定 `127.0.0.1:0`，为每个 Agent 会话生成独立的随机 256-bit Bearer Token。RSSH 通过 `session/new.mcpServers` 自动注入 `type: "http"`、实际监听 URL 和 `Authorization: Bearer …` 请求头。端点拒绝携带无效 `Origin` 的请求，对所有请求校验 Token。工具调用须等会话绑定成立后才可执行。会话结束时撤销 Token 并关闭对应端点，Token 不写入配置、提示或日志。[ACP v1 Session Setup](https://github.com/agentclientprotocol/agent-client-protocol/blob/main/docs/protocol/v1/session-setup.mdx) · [MCP Streamable HTTP](https://modelcontextprotocol.io/specification/2025-11-25/basic/transports#streamable-http)
- **协议标准通道。** `initialize.clientCapabilities` 同时声明 `fs` 的读写能力及 `terminal` 能力。实现 `fs/read_text_file`、`fs/write_text_file` 及 `terminal/create`、`terminal/output`、`terminal/wait_for_exit`、`terminal/kill`、`terminal/release`。文件方法走同一 SFTP 后端，终端方法走同一远端非 PTY exec 后端。`terminal/create` 审批后启动独立命令并返回会话绑定的终端句柄。其余方法通过该句柄读取有界输出、等待退出、取消和释放。`kill` 后仍可读取最终结果，`release` 清理仍运行的命令及句柄。无 HTTP 能力的 ACP v1 Agent 仍可通过这些原生能力调用远端工具。[ACP v1 File System](https://github.com/agentclientprotocol/agent-client-protocol/blob/main/docs/protocol/v1/file-system.mdx) · [ACP v1 Terminals](https://github.com/agentclientprotocol/agent-client-protocol/blob/main/docs/protocol/v1/terminals.mdx)

| MCP 工具 | 操作与返回值 | 默认审批 |
| --- | --- | --- |
| `rssh_exec` | 通过独立非 PTY 通道执行远端命令，返回 stdout、stderr、退出状态及各流截断标记。 | 逐次 |
| `rssh_read_file` | 通过 SFTP 读取远端文件并返回有界文本。 | 会话级放行 |
| `rssh_write_file` | 通过 SFTP 写入获批的远端路径和内容，返回写入结果。 | 逐次 |
| `rssh_list_dir` | 通过 SFTP 列出远端目录。 | 会话级放行 |
| `rssh_stat` | 通过 SFTP 返回远端路径的元数据。 | 会话级放行 |
| `rssh_terminal_snapshot` | 读取绑定窗格的终端可见文本、有限近期行及上下文摘要。 | 会话级放行 |
| `rssh_terminal_stage` | 将建议命令暂存为绑定窗格的待发送预览，由用户显式发送。 | 逐次 |

### 隔离、审批与会话生命周期

- **`StrictRemote`（默认）。** 为每个会话创建独立的空目录 `%TEMP%\rssh-agent-sandbox\<session-id>`，用其绝对路径作为 `session/new.cwd`，会话结束后清理。对支持关闭内置工具的适配器（如 `claude-agent-acp`）下发 `_meta.claudeCode.options.tools: []`。首轮注入结构化远端主机元数据（主机名、端口、SSH 用户）及边界提示，引导 Agent 使用所绑定的远端工具并说明审批要求。对通过 `session/request_permission` 提交的非 `rssh_*` 本地工具请求，默认拒绝并显示高危提示。工具来源根据已注册的桥接身份和会话核验，工具显示名仅供提示。
- **`Hybrid`（按会话手动解锁）。** 用户在当前协作会话显式解锁并选择本地目录后，可以结合本地文件与远端状态排查。目录用于本机 Agent 的 `cwd`，原生 `fs/*`、`terminal/*` 与 MCP 远端工具仍使用所绑定的 SSH 后端。审批卡片以醒目的 `LOCAL` 和 `REMOTE (user@host)` 色签标明操作范围。每次新开协作均从 `StrictRemote` 开始。
- **统一审批。** 两条桥接通道在执行前进入同一策略引擎。四项远端只读工具及对应原生读操作默认会话级自动放行，配置可改为逐次审批。三项远端执行、写入或暂存工具及原生 `fs/write_text_file`、`terminal/create` 默认逐次审批，卡片提供「允许一次 / 本次会话允许此类 / 拒绝」。会话授权限于本会话同类操作，`terminal/*` 的后续调用还须校验句柄归属。Agent 发来的 `session/request_permission` 答复与实际工具执行使用同一策略与调用上下文。
- **目标绑定与取消。** 待审批请求、会话授权、终端句柄和在途调用强绑定 `(PaneId, generation, ssh_session_id, agent_session_id)`。创建请求、处理审批答复及派发操作时核对绑定。关闭窗格、SSH 断线或重连换代时，立即使旧审批与授权失效、取消在途调用并回收句柄。结束会话时清理上述资源及 Agent 进程。切换 Agent 或隔离模式时，在当前窗格和 SSH 连接上建立新的 ACP 协议会话，以便应用新的 `cwd` 或 Profile，并重新授权。Agent 对话上下文从新 ACP 会话开始。取消本轮时通过 `session/cancel` 中止 Agent 响应及关联在途操作。丢弃迟到的审批、工具结果与流式消息，避免被复用到新会话。

### `rssh-ssh` 的远端执行与文件访问

- 复用 `SshTransport` 单 Actor 多路复用能力，在既有已认证传输上打开独立非 PTY `exec` 通道。分别收集 stdout 与 stderr，记录退出码，支持超时和主动取消。stdout 与 stderr 各自采用有界字节缓冲并返回对应截断标记。独立消费各通道输出，按 `SSH-05` 隔离积压及通道收尾。ACP `terminal/output` 按协议合并呈现，超出 `outputByteLimit` 时沿字符边界截去较早的输出，并返回 `truncated` 状态。[ACP v1 Terminals](https://github.com/agentclientprotocol/agent-client-protocol/blob/main/docs/protocol/v1/terminals.mdx)
- 通过 `russh-sftp 4.0.0` 在独立 SSH session 通道调用 `request_subsystem(true, "sftp")` 接入 SFTP，提供读写、目录列表及 stat。服务端禁用或拒绝 SFTP 时返回明确的子系统不可用错误，隔离失败的文件操作。远端文件路径和命令工作目录按 SSH 目标解释。
- 将 exec 与 SFTP 计入传输生命周期管理，Status Footer 的通道胶囊仅计入终端窗格通道。打开、取消、超时及关闭时回收受影响的独立通道，迟到的通道打开确认沿用既有显式关闭路径。[Clone Session 计划](2026-12-03-clone-ssh-session.md) · [SSH-05](../known-issues.md#active-issues)

### `rssh-terminal` 与 `rssh-config`

- 在 `TerminalEngine` 增加 `visible_text()`、`recent_lines(max_lines)` 与 `context_summary()` 只读导出 API，读取当前可见文本、有限近期行及摘要，保留终端光标、滚动位置、选区和输入状态。
- 新增 `AgentProfile`、`AgentAdapterKind`、`AgentIsolationMode`，使用独立 `agents.toml` 持久化配置。提供 DeepSeek Harness、Codex ACP、Claude Code ACP 三个内置预设及自定义 ACP v1 Profile，保存可执行文件、参数和环境变量配置。敏感 env 由 `CredentialStore` 写入系统 keyring，`agents.toml` 只保存凭据引用。
- 在 `AppSettings` 增加默认 Profile、抽屉宽度、默认隔离模式和只读放行偏好。初始默认隔离模式为 `StrictRemote`。`Hybrid` 偏好用于模式选择界面的预选，当前协作仍须手动解锁后才生效。已有设置缺少新增字段时采用默认值。

### `rssh-app` 的会话编排

- `AppView` 从当前已连接窗格取得目标元数据、终端上下文与 `SshTransport`。启动本机 Agent，完成 `initialize` 后用会话目录及协商得到的 MCP 配置发起 `session/new`，再绑定返回的 `agent_session_id`。Agent 的 `session/update` 驱动抽屉中的流式消息和工具状态。`session/request_permission` 与桥接调用经统一策略引擎触发内联审批。
- 终端快照只从绑定窗格读取。选区和视口内容先显示为可移除的上下文芯片，随用户发送的消息提交。暂存工具产生可检查的待发送内容，审批通过后也须由用户显式操作才向终端输入。抽屉显示握手、执行、等待审批、取消及失效状态。

## 4. UI/UX 规范对齐

- **布局。** 在 `AppView::render` 中部 flex 行右侧挂载默认收起的 `AgentDrawer`。默认宽 `360px`，可拖拽至 `280–560px`，以 `1px` `border.subtle` 分隔。收起时沿用现有终端画布布局，展开时终端占用中部剩余空间。两种主题均严格使用 `RsshTokens` 及 `4px` 栅格。[§1 设计理念](../ui-ux-spec.md#design-principles) · [§2 空间与窗口布局](../ui-ux-spec.md#window-layout) · [§4 色彩 Token](../ui-ux-spec.md#color-tokens) · [§5 字体排版与间距](../ui-ux-spec.md#typography)
- **入口。** `Ctrl+Shift+A` 展开或收起抽屉。Command Palette 新增 `Toggle Agent Drawer`、`Switch Agent Profile`、`Send Selection to Agent`、`Send Visible Terminal to Agent`、`Manage Agents`。两个发送上下文命令分别在有选区和可用终端视口时将对应内容加入草稿。快捷键由应用层消费，终端获取焦点时也不向 PTY 发送按键。[§3 渐进式浮层组件](../ui-ux-spec.md#progressive-overlays) · [§3.1 Command Palette](../ui-ux-spec.md#command-palette) · [§6 Windows 键盘优先快捷键](../ui-ux-spec.md#windows-keyboard-shortcuts)
- **抽屉交互。** 顶部切换栏显示目标、模式及 Agent。会话区展示流式消息、可折叠工具卡片、内联审批卡片及 `LOCAL` / `REMOTE (user@host)` 色签。底部输入区显示选区或视口上下文芯片，`Enter` 发送，`Shift+Enter` 换行，`Esc` 或取消按钮中止当前轮次。[§3 渐进式浮层组件](../ui-ux-spec.md#progressive-overlays) · [§4 色彩 Token](../ui-ux-spec.md#color-tokens) · [§6 Windows 键盘优先快捷键](../ui-ux-spec.md#windows-keyboard-shortcuts)
- **设置。** Settings Modal 新增 `Agents` 分页，管理内置及自定义 Profile 和默认偏好。提供「测试 ACP 握手」按钮，在无需 SSH 连接的情况下运行所选 Agent 的 `initialize`，显示协议版本、协商能力或启动错误，并回收测试进程。实施阶段同步补充 UI/UX 规范中的抽屉布局、Agent 交互与快捷键描述。[§2 空间与窗口布局](../ui-ux-spec.md#window-layout) · [§3 渐进式浮层组件](../ui-ux-spec.md#progressive-overlays) · [§6 Windows 键盘优先快捷键](../ui-ux-spec.md#windows-keyboard-shortcuts)

## 5. 拆解任务清单（Task Breakdown）

- [x] **M1 · `rssh-ssh`。** 在共享 `SshTransport` 上交付非 PTY exec 与 SFTP，覆盖输出分流与截断、超时与取消、通道拒绝、断线与背压隔离，以及终端窗格计数。
- [x] **M2 · `rssh-terminal` + `rssh-config`。** 交付三项终端导出 API、`agents.toml` 与 Profile 预设、自定义及凭据管理，并为旧版 `AppSettings` 提供兼容默认值。
- [x] **M3 · `rssh-acp`。** 交付 ACP v1 客户端与 Windows 进程托管、Streamable HTTP MCP Bridge、原生 `fs/*` 与 `terminal/*` 桥接、隔离与审批策略。用 Mock ACP Agent 完成两条通道端到端测试。
- [x] **M4 · `rssh-app` + UI/UX 规范。** 接入窗格绑定、抽屉、Command Palette、上下文芯片、内联审批及 `Agents` 设置分页，验证快捷键、两种主题和会话状态，同步 [UI/UX 规范](../ui-ux-spec.md)。
- [x] **M5 · 本机握手、联测与归档。** 完成本机 `dsh --profile acp` 真实握手、Mock ACP 与 SSH 回环联测、Windows 原生双主题回归和工作区全量验证。验收结果及真实外部模型与远程 SSH 的实操安排见第 8 节。[CHANGELOG.md](../../CHANGELOG.md) · [已知问题](../known-issues.md)

## 6. 验收标准与验证方式（Acceptance Criteria & Verification）

### SSH 回环、终端导出与配置

- 使用回环 SSH 服务记录 TCP 建连、认证及通道请求。完成一次认证后执行获批的命令和 SFTP 操作，确认只新增独立 exec 与 SFTP 通道、exec 无 PTY 请求，原窗格继续交互，Status Footer 的终端窗格通道数正确。
- 让测试命令分别向 stdout、stderr 产生超出各自上限的输出并返回指定退出码。验证两路输出分离、独立截断和退出码准确。模拟执行超时、主动取消、通道积压、迟到的打开确认与 SSH 断线，确认受影响通道被回收，仍存活的其他通道正常工作。
- 验证 SFTP 文本读写、列表、stat 和子系统被禁用的明确提示。禁用 SFTP 后，终端窗格和独立 exec 仍可用。
- 对包含滚动区、选区和宽字符的终端调用三个导出 API，核对文本、行数上限、摘要及终端状态。用旧配置启动验证默认值，保存预设与自定义 Profile 后重新加载，核对 `agents.toml` 及 keyring 引用，确认敏感 env 无明文落盘。

### Mock ACP Agent 端到端与权限回归

- Mock 声明 `mcpCapabilities.http` 后核对 `session/new` 注入的 HTTP 端点和认证头。完成 MCP 握手并列出全部 7 个工具，以真实工具调用覆盖各自的远端或窗格后端。缺失、错误或已撤销的 Token 及不受信任的请求来源均被拒绝，旧端点不得访问新会话。
- 让 Mock 关闭 HTTP 能力，分别调用原生文件读写和终端创建、输出、等待、终止、释放。核对与 MCP 相同的后端与审批结果、终端句柄归属和释放后的错误。用不兼容协议响应验证握手错误能区分版本与能力问题。
- 验证 `StrictRemote` 的独立空 `cwd`、首轮远端元数据及边界提示、受支持适配器的 `tools: []` 设置和本地权限默认拦截。验证 `Hybrid` 只能由当前会话显式解锁，并使用所选本地目录。会话退出后检查临时目录已清理。
- 检查四项只读工具默认放行及配置改为逐次审批的行为。对执行、写入、暂存和对应 ACP 原生操作分别验证「允许一次 / 本次会话允许此类 / 拒绝」，并确认拒绝时没有远端副作用。暂存获批后只出现绑定窗格的待发送预览。
- 在审批等待和操作运行期间分别关闭窗格、断开 SSH 或重连换代。验证旧请求即刻失效、在途调用被取消、跨会话终端句柄被拒绝，迟到结果无法应用到新窗格。另覆盖 `Esc`/按钮取消、切换 Profile 和退出应用时的清理。

### Windows 原生交互与真机 SSH

- 在 Windows x64 验证 `.cmd`、`.bat` 与 `.exe` 启动路径，覆盖含空格的路径和参数、握手失败、异常退出及进程树回收。检查启动时无控制台闪烁，stderr 有界且可用于定位错误。
- 在两种主题下验证抽屉默认收起、尺寸与拖拽边界、五项 Command Palette 命令、快捷键和焦点归属。核对终端上下文芯片的添加、移除与随消息提交，流式消息、工具折叠卡片及审批色签。验证 `Enter`、`Shift+Enter`、`Esc` 与取消按钮的行为，终端获取焦点时 `Ctrl+Shift+A` 不泄漏给 PTY。
- 在「测试 ACP 握手」中运行本机 `dsh --profile acp`，记录实际版本、ACP v1 协商结果与 HTTP 能力。连接允许测试的真实 SSH 主机，通过同一个已认证窗格启动 Agent，验证发现 MCP 工具、读取指定临时目录与终端快照、审批执行命令、审批写入并读回测试文件，以及拒绝写入时原文件保持一致。随后用断线或重连确认旧审批与端点失效。

### 构建与测试

获批并进入实施后，在通过 `vcvars64.bat` 初始化的 VS x64 环境执行。`where.exe link.exe` 首项须为 MSVC x64 链接器。沿用项目约定的 toolchain、profile、features、target 及环境配置的 Cargo 产物目录。各里程碑先执行对应包检查，按需执行定向测试，M5 完成工作区检查和全量测试。

```bat
where.exe link.exe
cargo check -p rssh-ssh --locked
cargo check -p rssh-terminal -p rssh-config --locked
cargo check -p rssh-acp --locked
cargo check -p rssh-app --locked
cargo test -p rssh-ssh -p rssh-terminal -p rssh-config -p rssh-acp -p rssh-app --locked
cargo check --workspace --locked
cargo test --workspace --locked
```

## 7. 风险与回滚策略（Risks & Mitigations）

- **共享连接背压。** 单个 exec、SFTP 或终端通道持续积压时可能拖慢共享传输。使用独立、有界队列消费输出，截断超量命令输出，必要时关闭积压通道，并复用 `SSH-05` 回环场景验证其他通道可继续使用。[SSH-05](../known-issues.md#active-issues)
- **Windows `.cmd` 进程树与黑框闪烁。** 批处理 shim 可启动额外的解释器和子进程。按文件类型解析可执行入口，使用 `CREATE_NO_WINDOW`，在支持的 Windows 启动路径用 Job Object 管理进程树，在启动失败、取消启动或会话结束时回收子进程。通过包含子进程的测试 shim 和实际 Agent 验证。
- **本机内置工具逃逸。** 空 `cwd` 和边界提示提供工作目录及任务约束，子进程的系统权限由适配器与 OS 决定。仅使用用户配置且信任的本机适配器，缩减传入环境，按能力禁用内置工具，严格拦截已回调的本地权限请求。对可能直接运行本地工具而不回调审批的适配器，在 Profile 和会话界面标明该限制。
- **Agent 兼容性。** 未声明 HTTP 能力的 ACP v1 Agent 使用原生能力通道。若 Agent 同时只使用内置工具，界面提示远端工具不可用。旧版 Gemini CLI 等 Agent 若协商的协议版本不兼容，停止建会话并提示实际版本或缺失能力。
- **SFTP 子系统被禁用。** 服务端拒绝子系统时将错误限定在当前文件调用，提示用户检查远端 SFTP 配置。SSH 终端、exec 及终端上下文仍可使用。
- **断线或重连导致审批过期。** 已放行或正在审批的请求可能与通道关闭和重连确认交错。失效处理撤销旧授权和 Token，终止在途调用。在派发前复查会话四元组，拒绝迟到的审批和跨会话句柄，避免串台。已经提交的远端操作按对端实际状态处理。
- **回滚范围。** UI 或适配器回归时，撤回抽屉、命令、快捷键和 `Agents` 分页入口，并停用 ACP 进程、桥接端点和权限绑定。后端回归时，一并撤回本计划新增的 exec/SFTP 接入及 `rssh-acp` 工作区依赖，保留 Clone Session 的共享 SSH 与 PTY 通道路径。保留用户的 `agents.toml` 和 keyring 条目供恢复，按实际发布范围同步 UI/UX 规范、变更日志及已知问题。

## 8. 完成记录（Completion Log）

- 完成日期为 `2026-12-03`。
- 通过 `vcvars64.bat` 初始化 VS 2026 x64 环境，使用 Rust `1.100.1` 和现有 Cargo 产物目录。`where.exe link.exe` 的首项为 `D:\Program Files\vs2026\VC\Tools\MSVC\14.51.36231\bin\Hostx64\x64\link.exe`。
- `Cargo.lock` 维持 `gpui-kit 0.12.0`、`gpui-pre 0.3.15`、`russh 0.65.4`、`alacritty_terminal 0.26.0`、`tokio 1.54.1`，无 `gpui 0.2.2`。复核了 MCP 回环绑定、Bearer Token 与 Origin 校验和会话关闭后撤销、`agents.toml` 仅保存已标记敏感 env 的凭据引用，以及 `active_channels()` 仅统计 PTY 窗格。
- `cargo fmt --all -- --check` 与 `cargo check --workspace --locked` 均通过。`cargo test --workspace --locked` 共 179 项通过、0 项失败、2 项默认忽略，构建与测试均为 0 警告。各 crate 的通过数与忽略数分别为 `rssh-acp` 17/1、`rssh-app` 32/1、`rssh-config` 24/0、`rssh-ssh` 52/0、`rssh-terminal` 28/0、`rssh-zmodem` 26/0。
- `cargo test -p rssh-acp --test real_dsh --locked -- probe_real_dsh_acp_handshake --ignored --nocapture` 单独运行成功，1 项通过，耗时 4.62 秒。默认 DeepSeek Harness 预设启动本机 `dsh 0.1.5-rc.1`，通过 `probe_agent_handshake` 获得 `agent_name=deepseek-harness-acp agent_version=0.0.1 protocol_version=1 supports_http_mcp=true supports_sse_mcp=false`。Windows Job 观察到的 3 个适配器进程均已退出，临时 `DSH_HOME` 已删除。
- Mock ACP 与 SSH 回环端到端测试通过，覆盖 HTTP MCP 和原生 ACP 两条远端桥接通道。Windows 原生 GPUI 测试在 Obsidian Slate 和 Porcelain Mist 两种主题下验证了抽屉默认收起、`Ctrl+Shift+A` 开关抽屉、终端焦点及按键与 PTY 的隔离。拖拽、命令面板和审批卡片的人工逐项交互留待实操。
- 使用真实外部模型 API Key 和远程 SSH 服务器的端到端对话，留待用户配置各自密钥与目标主机后实操确认。
- 发布记录和适配器内置工具的审批边界已归档。[CHANGELOG 的本地 ACP Agent 协作条目](../../CHANGELOG.md#added) · [ACP-01](../known-issues.md#active-issues)
