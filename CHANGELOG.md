# Changelog

本文件记录 RSSH 的重要变更，遵循 [Keep a Changelog 1.1.0](https://keepachangelog.com/en/1.1.0/)。

## [Unreleased]

### Added

- 同名终端以短编号区分，标签提示列出地址、端口及状态。会话栏标记已连接的配置。Agent 输入区标明目标，并提供 `Go to pane` 返回绑定窗格。
- 状态栏传输进度支持点击定位来源窗格，标签箭头显示传输方向。
- 默认在本地按大小轮转保存 SSH/Agent 传输诊断日志，仅写入白名单脱敏字段。
- 观测 TCP 流的读写与 EOF，SSH 断连快照包含 TCP 统计及该连接最多 128 条近期事件。
- Agent 时间线支持拖选与一键复制消息、暂存命令和 stderr。Hybrid 新增 `Browse…` 原生目录选择入口。
- 标题栏新增 `Agent` 抽屉切换按钮，可显示展开态、待审批数量和运行状态。
- 新增本地 ACP Agent 协作。SSH 窗格可打开右侧抽屉，让本机 Agent 分析终端内容，并通过 Streamable HTTP MCP 或 ACP 原生接口复用当前连接的 SSH exec 和 SFTP。远端工具按窗格绑定并统一审批。默认使用严格远端模式，混合模式须在当前会话手动解锁。Settings 的 `Agents` 分页支持管理 Agent 配置和测试 ACP 握手。
- 新增 ACP v1 模型选择。通过 Agent 抽屉或 Command Palette 的 `Switch Agent Model` 在空闲会话中切换模型，保留对话及会话授权。Settings 的 `Agents` 分页可为 Profile 保存默认模型，并从已发现的模型中快速填入。
- 新增 `Clone Session`。通过标签右键菜单、Command Palette 或 `Ctrl+Shift+N` 在已认证的 SSH 连接上打开独立终端。已连接窗格的分屏默认复用连接，状态栏在共享时显示通道数。服务端拒绝新增通道时，克隆窗格提供 `Connect as New Session`。
- 堡垒机主机密钥变更时显示旧、新算法和 SHA-256 指纹，允许仅本次接受或持久替换已核对的密钥。默认中止连接，持久替换在文件原子写入成功后才继续认证。
- 初始化 Git 仓库与 SDD 协作文档体系，建立计划审批、验收和变更回写流程。
- 归档 WindTerm 2.6.0 REA 调研基线，记录静态证据与待实测边界。
- 记录 Rust 与 `gpui-kit` 技术栈调研、五 crate 架构和四阶段路线图。
- 定稿架构师 UI/UX 规范，涵盖视觉 Token、窗口布局、键盘交互和 ZMODEM Transfer HUD。
- 新建首期 Foundation & MVP 计划，状态为 `Awaiting Approval`。
- 完成 M1.1 的五 crate Cargo Workspace，保留 `Cargo.lock`，固定 Rust 1.100.1，并在 Windows x64 MSVC 环境验证 `gpui-kit 0.12.0` 主窗口和 `gpui-pre 0.3.15` 类型体系。
- 实现 Wave 3 的 RSSH 窗口外壳、双主题、会话管理、命令面板、多标签和递归分屏。快速连接历史会随应用重启保留，保存的凭据使用系统凭据库。
- 将 SSH、PTY 和终端渲染接入应用，支持主机密钥校验、临时认证、终端搜索和 Windows 快捷键。
- 接入双向 ZMODEM、原生文件选择器、固定下载目录、文件冲突决策、传输进度和完成通知。已在 Windows 客户端与 WSL OpenSSH 的 `lrzsz 0.12.21rc` 间验证双向批量传输。

### Changed

- 工作区根据实际终端字体优先保留 80 列。空间不足时暂时收起会话栏，`Ctrl+B` 可浮动访问。放宽窗口后恢复原布局偏好。
- `Ctrl+K` 优先列出打开的终端和分屏、最近连接及保存的会话，支持分组、模糊匹配高亮、滚轮和跨组键盘导航。连接后状态栏提供 `Download (sz)` 与 `Upload`。
- Agent 的文件读取、写入、目录列表和属性查询按 SSH 连接复用一个持久 SFTP 通道。空闲通道在 60 秒后自动回收，也会在最后一个终端及其他后台通道关闭后回收。
- 每条 SSH 连接的后台 exec 与 SFTP 通道合计默认上限为 4。交互终端与 `Clone Session` 直接打开，后台请求排队计入原始超时。空闲的共享 SFTP 通道可为排队的 exec 让出名额。
- 统一 Agent 抽屉顶部三个选择器的排版，重做 Strict Remote／Hybrid 隔离卡片。Agents 设置采用分组卡片、`2×2` Adapter 网格与按 Provider 分组的默认模型候选。ACP 握手完成后自动滚至诊断结果。
- 精修会话标签右键菜单。Settings 采用固定顶栏与双栏 Agent Profile 编辑器，Agent 抽屉使用浮层选择器、分层消息时间线和一体化输入区。
- DSH、Codex 和 Claude ACP 会复用本机 Agent 的凭证及配置，并继承代理和自定义 CA 环境。Codex 和 Claude 优先使用已安装的 ACP 适配器。
- 精修会话栏色标、`Ctrl+K` 胶囊、Launchpad 和浮层。清理未使用的依赖声明，并将仅用于 SSH 指纹测试的依赖移入 `dev-dependencies`。

### Fixed

- 快速连接支持堡垒机要求的 `username/server/account` 复合登录名。遇到明确的网关路由错误时，`rssh_exec` 保留原始输出并提示如何重连或暂存命令。脱敏诊断记录 exec 请求拒绝、退出状态、信号、终止方式及两路输出的字节数和截断标记。
- `Ctrl+C` 和 `Esc` 不再跨窗格取消后台传输。终端搜索与 Agent 轮次按焦点处理 `Esc`。前台传输卡片与通知避开 Agent 输入区。
- 保留 SFTP 在 EOF 前交付的完整末帧，并让最后一个 PTY 退出时已排队的 SFTP 请求继续执行。
- 为 SSH 通道收尾的 EOF 和 Close 分配独立超时。迟到的 Open 确认由有界集合跟踪，Close 入队超时会保留配额并重试。克隆 PTY 与后台通道使用独立的 Open 和清理配额。
- 窗格、Agent 抽屉及 MCP、ACP 工具调用均保留 SSH 断开原因，诊断摘要可复制对应的实例和传输 ID。
- 共享 SFTP 通道遇到操作超时、取消、远端关闭或句柄关闭失败时会立即淘汰，下次调用按需重建。普通文件状态错误可以继续复用当前通道。
- SSH 断线提示和后台工具错误统一保留远端 `SSH_MSG_DISCONNECT` 的原因码与说明。TCP 连接启用 `TCP_NODELAY`，并随 SSH 保活配置启用 TCP Keepalive，探测间隔为 10 秒。
- 阻止默认模型列表和握手 stderr 的滚轮事件传到外层表单。时间线聚焦时由时间线处理复制快捷键，暂存命令复制保留命令原文。打开隔离浮层时隐藏头部重复警示。
- 会话标签右键菜单优先消费 `Esc`，保留终端搜索、文件传输和 Agent 轮次。切换或编辑 Agent Profile 会清理旧草稿的 ACP 握手诊断。
- 修复 Windows 终端复制与粘贴。`Ctrl+Shift+C/V` 按终端焦点处理，空白选区保留现有剪贴板内容。支持 `Ctrl+Insert` 复制、`Shift+Insert` 粘贴，以及非远端鼠标报告模式下右键复制并清除选区或粘贴。
- 修复传输期间会话搜索框的 `Ctrl+C` 被抢占的问题。表单保留常规编辑快捷键，终端聚焦时 `Ctrl+C` 继续中断远端命令或取消传输。
- Windows Release 构建启用 `windows_subsystem = "windows"`，消除启动时额外弹出的控制台窗口。Debug 构建保留控制台日志。
- 修复终端有焦点时按 `Tab` 或 `Shift+Tab` 跳到会话搜索框的问题。两键现在向 SSH PTY 发送对应控制序列并保持终端焦点，其他控件仍支持双向 Tab 导航。
- 支持 OpenSSH `|1|` 哈希主机记录的端点匹配、主机密钥算法偏好和吊销校验，覆盖默认及显式端口。
- 堡垒机连接优先协商目标 `known_hosts` 已记录且客户端已允许的主机密钥算法，避免服务端同时提供多种算法时误报指纹变更。CA 记录不参与普通主机密钥比较，命中吊销记录的密钥仍会被拒绝。
- 密码或私钥部分认证成功后，在同一连接继续 `keyboard-interactive`。服务端仅提供交互认证时，密码模式会显示服务端提示，由用户输入密码和动态口令。弹窗支持同轮多个提示、多轮输入和取消。
