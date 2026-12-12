# 已知问题与前置技术风险

## Active Issues

| ID | 问题及影响 | 当前行为 |
| --- | --- | --- |
| ZMODEM-01 | 远端接收端的 `ZRINIT` 未声明 `CANFC32` 时，`zmodem2 0.7.3` 的发送端缺少 CRC16 回退。 | RSSH 在发送文件前停止上传并显示明确错误。下载支持 CRC16。使用发布版 `lrzsz 0.12.21rc` 的双向批量传输已在回环测试通过。 |
| SSH-03 | `russh 0.65.4` 等待 `keyboard-interactive` 答复时暂停读取连接。远端在弹窗打开期间断线，RSSH 可能仍显示提示。 | 用户仍可按 `Esc` 取消。提交答复后，连接会继续处理远端断线。 |
| SSH-05 | `russh 0.65.4` 在共享连接的事件循环中等待单通道接收，应用层无法单独暂停该通道的 SSH 接收窗口。客户端先关闭通道时，库仍可能残留本地 `ChannelRef`。 | RSSH 为各通道缓冲输出，积压达上限时关闭对应通道并显示原因。Agent 每连接复用一个 SFTP 通道，默认空闲 60 秒回收，后台通道默认并发上限为 4。默认轮转保存本地脱敏诊断日志，断连快照含 TCP 流统计和该连接最多 128 条近期事件。已修复 SFTP 末帧 EOF、最后一个 PTY 与排队 SFTP 的竞态，并为收尾 EOF 与 Close 分配独立预算。迟到 Open 的待清理记录有上限，断开原因可跨窗格、Agent、MCP 和 ACP 保留。RSSH 按 Profile 配置 TCP Keepalive，并保留 `SSH_MSG_DISCONNECT` 的原因码和消息。共享传输的通道隔离与 P1 独立 Agent 连接待抓取真实 `early eof` 断连快照后决策。 [SSH/Agent 传输诊断计划](plans/2026-12-09-ssh-agent-diagnostics-and-channel-races.md) |
| ACP-01 | 部分本机 ACP 适配器可直接调用内置本机工具，操作可能绕过 RSSH 的 `session/request_permission` 审批。 | RSSH 的审批策略覆盖远端桥接调用和适配器提交的权限请求。严格远端模式在适配器支持且 Profile 启用该选项时请求禁用内置本机工具。Agent 抽屉会提示此边界。 [本机 ACP Agent 协作计划](plans/2026-12-03-local-acp-agent-collaboration.md) |
| ACP-02 | 部分堡垒机仅在交互终端中记住已选主机，独立的 exec 和 SFTP 通道仍需要目标路由。网关可能将错误写到 stdout。 | 按网关要求使用复合登录名重连，例如 `user/server/account@bastion:2222`。若终端已在目标主机，可让 Agent 用 `rssh_terminal_stage` 暂存命令，用户核对并执行后再用 `rssh_terminal_snapshot` 读取输出。 |

## Pre-Verified Environment & Dependency Constraints

| ID | 环境或依赖约束 | 处理方式 |
| --- | --- | --- |
| ENV-01 | 本机默认 PowerShell 先解析到 Git 的 `link.exe`，其后才是 MSVC 链接器。 | 通过 `vcvars64.bat` 初始化 VS x64 开发者环境。在同一终端用 `where.exe link.exe` 确认首项为 MSVC 后运行 Cargo。若本机初始化提示找不到 `vswhere.exe`，可将 Visual Studio Installer 目录加入当前终端的 `PATH` 后重试。 |
| DEP-01 | `gpui-pre 0.3.15` 与 `gpui 0.2.2` 属于不同 crate，名称相同的 GPUI 类型也具有不同类型身份。 | 使用 `gpui-kit 0.12.0` 的单一 GPUI 类型体系，锁定 `gpui-pre =0.3.15`，检查依赖树以排除 `gpui 0.2.2`。 [发布清单](https://docs.rs/crate/gpui-kit/0.12.0/source/Cargo.toml) |
| DEP-02 | `zmodem2 0.7.3` 发送端使用 `ZBIN32`，缺少根据对端能力回退 CRC16 的路径。跨分片裸 `CAN×5` 的识别与 `ZFIN` 后 `OO` 的终端流边界需由适配层补齐。文件长度与偏移使用 `u32`，上限为 4 GiB−1。 | 在 `rssh-zmodem` 补足并验证上述协议路径。对超出可表示范围的文件显式报错，避免偏移回绕。 [发送端源码](https://docs.rs/crate/zmodem2/0.7.3/source/src/sender.rs) · [接收端源码](https://docs.rs/crate/zmodem2/0.7.3/source/src/receiver.rs) |
| DEP-03 | `ssh2-config 0.9.0` 缺少 `Match` 与 OpenSSH 令牌展开。含 `ProxyCommand` 的导入条目依赖指定代理语义。 | 导入时保留依赖语义并提示未支持项。在代理语义未能兑现时阻止该会话连接，禁止静默降级直连或执行导入的命令。 [上游文档](https://docs.rs/crate/ssh2-config/0.9.0) |
| ENV-02 | 本机 Windows OpenSSH `ssh-agent` 的启动模式是 `Disabled`，状态为 `Stopped`。 | MVP 验证密码和私钥文件认证。Windows Agent 集成阶段在测试环境单独验证 Pageant 与 OpenSSH Named Pipe。 |
| ENV-03 | `gpui-pre-macros 0.3.15` 使用 Rust 1.100.0 起稳定的 `str::trim_prefix`。Rust 1.95.0 会在编译该依赖时报告 `E0658`。 | 工作区通过 [`rust-toolchain.toml`](../rust-toolchain.toml) 固定 Rust 1.100.1。 [Rust 标准库](https://doc.rust-lang.org/std/primitive.str.html#method.trim_prefix) |
| REA-01 | WindTerm 2.6.0 REA 基线来自静态分析，CJK、Emoji、IME 的渲染行为与帧率，以及 `lrzsz` 实际互通等运行时边界尚待实测。 | 在实施阶段记录 Windows 渲染与输入实测结果，并用真实 `lrzsz` 对端验证双向传输。 [WindTerm 2.6.0 REA 调研归档](research/windterm-2.6.0-rea-report.md) |

## Resolved

| ID | 问题及影响 | 修复结果 |
| --- | --- | --- |
| UI-01 | 其他窗格有活跃传输时，当前终端的 `Ctrl+C` 或 `Esc` 可能误取消后台任务。传输卡片还可能遮挡 Agent 输入区。 | 取消操作限定到聚焦终端。后台任务通过状态栏定位，前台卡片避开 Agent 抽屉。[终端优先工作区](plans/2026-12-12-terminal-first-workspace.md) |
| SSH-01 | 堡垒机提供多种主机密钥时，默认协商顺序可能选中未记录的算法并报告指纹变更。CA 记录也可能触发普通密钥变更提示。 | 优先协商目标已知且客户端已允许的主机密钥类型。普通主机密钥校验跳过 CA 记录，仍拒绝匹配的吊销密钥。 |
| SSH-02 | 密码或私钥认证需要第二因素，或堡垒机只开放交互认证时，会话可能在显示动态口令提示前结束。 | 会话根据服务端返回的认证阶段和可用方法切换到交互认证，按提示接收用户输入。 |
| SSH-04 | 堡垒机更换主机密钥后，RSSH 直接中止连接。OpenSSH `known_hosts` 中的 `|1|` 哈希记录无法匹配。 | 弹窗显示旧、新算法和指纹，默认中止，也支持单次接受和持久替换。持久替换会在写入锁内复核记录，过期决策会被拒绝。哈希记录参与算法偏好、主机密钥比对和吊销校验。 |
