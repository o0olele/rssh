# WindTerm 2.6.0 REA 调研基线

本报告归档 Windows x64 发布目录 `D:\E\WindTerm_2.6.0` 的只读静态调研。前序 REA 分析记录见 Paseo Agent `cb29d50f-3920-4c43-9e32-14dcd87adc31`。下文的发布文件路径相对于该目录，字符串偏移为文件偏移，反汇编地址为虚拟地址（VA）。本次归档复核了主程序哈希、依赖和关键发布配置。

## Observed · 静态观测

### 样本身份与依赖

| 样本或组件 | 观测与定位 |
| --- | --- |
| `WindTerm.exe` | SHA-256 `e03f27577d8200b89be382be20c7e7b543f4937a65f4e2e81cc27c38a64f6452`。REA 6.7.0 `inspect-pe-resources` 记录 `ev_c23f920ff49c9e98afad21e6d5140f241124945a3204ea5243b0ac0cee7a690b` 识别出 x64 PE32+ 及 4 个图标、1 个图标组和 1 个 manifest。 |
| Qt **5.15.2** | `WindTerm.exe` 导入 `Qt5Widgets.dll`、`Qt5Gui.dll`、`Qt5Qml.dll`、`Qt5Network.dll`、`Qt5Multimedia.dll`、`Qt5SerialPort.dll`、`Qt5Svg.dll` 和 `Qt5Core.dll`。DLL 版本资源标记 `5.15.2.0`，`qt.conf:2` 将插件目录指向 `plugins`。`global/wind.config` 和 `global/themes/` 提供 GUI 主题，发布样式含 QSS。 |
| libssh **0.9.6** | `ssh.dll` 导出 `ssh_new`、`ssh_userauth_*`、`sftp_*`。文件偏移 `0x46400` 和 `0x4A428` 分别含 `SSH-2.0-libssh_0.9.6` 和 `0.9.6/openssl/zlib`。 |
| lrzsz **0.12.20** | `vendors/lrzsz/version.txt` 标记 `0.12.20`，同目录提供 `rz.exe` 和 `sz.exe`。主程序到这些工具的启动路径见下文。 |
| 终端与辅助程序 | 主程序含 `TerminalView`、`TerminalKeyboard`、`ScintillaQt`、`ConPty` 和 `WinPty` 的 RTTI，导入 `winpty_*`，并含 `CreatePseudoConsole` 字符串。随包有 `winpty.dll`、`winpty-agent.exe`、`vendors/vcxsrv/` 等。`terminal/commands/` 有 3,809 份静态命令定义，`terminal/terms/` 含 VT/xterm 语法和 Shell 标记规则。 |

上列 REA Evidence ID 对应主程序 PE 资源检查。同批调研另用发布文件、PE 导入导出表、原始字节与局部 LLVM 反汇编取得其余静态证据。REA 分析及本次归档均未启动 WindTerm 或随包进程。

### 会话、终端与扩展功能

| 区域 | 观测与定位 |
| --- | --- |
| 会话与认证 | 会话键含 `session.group`、`session.label`、`session.color` 和 UUID。`global/wind.actions:487` 一带定义会话管理和导入动作。主程序包含 OpenSSH 导入、`ProxyJump` / `ProxyCommand` 与多跳槽位标识。`terminal/configs/session.config:38` 一带默认启用密码、公钥、键盘交互和主机指纹校验，Agent 默认关闭。 |
| 标签、分屏与输入 | `global/wind.actions:2256` 一带提供横竖分屏及标签组织动作，`:603` 一带定义 A–D 四个同步输入通道。动作表也包含终端搜索和关键词高亮。 |
| Shell 集成 | `global/wind.config:43` 一带提供命令补全、历史和 QuickBar 默认设置。`global/wind.actions:370` 一带定义 Outline 的定位、预览、复制输出和重执行动作。`terminal/terms/xterm-256color.term:129` 一带可见 OSC 133 命令标记与 OSC 7 / 9;9 工作目录标记。 |
| SFTP 与转发 | `global/wind.actions:172` 一带提供独立文件面板动作，`:646` 定义隧道管理入口。主程序导入 SFTP 初始化、异步读写，以及 SSH 本地、动态和远程转发相关通道 API。 |

### ZMODEM `rz` / `sz`

| 环节 | 观测与定位 |
| --- | --- |
| 握手检测 | `terminal/terms/xterm-256color.term:186` 及多份 VT 语法中，`ZmodemSend` 匹配 CAN（`0x18`）后的 `B01` 类头，`ZmodemReceive` 匹配 `B00` 类头。规则还约束头字段、行尾与 XON。`ModemClose` 匹配十个 CAN 后接十个退格。 |
| 上传、下载与进程 | `global/wind.actions:730`、`:799` 的手动收发动作以终端已加载、支持该方向且当前无 modem 传输为前提。`terminal/configs/session.config:3`、`:87` 指定 ZMODEM 默认上传协议、固定下载目录默认关闭以及远端上传命令 `rz\r`。`WindTerm.exe` 的 `0x1401A4320` 按方向为本地上传 `sz.exe` 或下载 `rz.exe` 组装 `-b -e -v` 后由 `QProcess` 启动。发送选择文件，接收选择目录，固定下载目录分支检查目录是否存在且可写。 |
| 同名冲突 | 发送侧在 `WindTerm.exe` 的 `0x14006DED0` 将决策映射为覆盖 `-y`、源更新 `-n`、源更新或较长 `-N`、追加 `-+`、重命名 `-E`、续传 `-r` 或跳过所对应的空参数。发送回调将选择带入命令行。已检查的接收目录分支中未见同一个选择器。 |
| 进度 | 主程序含 `ModemProgressBar`、`modemProgress`、`modemFinished` 标识，格式字符串含百分比、数量、速率与 ETA。 |
| 取消 | `global/wind.actions:532` 调用 `cancelModemTransmitting()`。`global/wind.keymaps:997`、`:1319`、`:1692` 在远程按键模式下，仅当当前终端正传输时把 `Ctrl+C`、连续两次 `Ctrl+X`、`Meta+C` 分派到 `Terminal.CancelModem`。 |

## Inferences · RSSH 设计取舍

- 会话保存连接参数和凭据引用，SSH 连接管理通道，视图管理标签与分屏。该边界便于独立管理视图生命周期，并为多跳、SFTP 和端口转发预留扩展点。
- 首期把 ZMODEM 作为每个终端通道的原生字节流状态机，支持自动检测和手动入口。协议处理字节流与终态事件，GPUI 处理选择、冲突、进度和取消。后续 SFTP 可复用传输状态与 HUD。
- 保留会话管理、多标签与分屏的使用价值。搜索、高亮、命令大纲与折叠、快捷命令、同步输入及多跳纳入后续生产力阶段，以 OSC 133 和 OSC 7 作为 Shell 集成的结构化输入。
- 使用 GPUI 原生视图和架构师定义的视觉 Token，移除 Qt 重工具栏、QSS、客户端外置 lrzsz、VcXsrv、WinPty 与大规模静态命令字典。阶段与体验以 [产品愿景](../vision.md) 和 [UI/UX 设计规范](../ui-ux-spec.md) 为准。

## Unknowns · 待运行时验证

- ZMODEM 握手跨读取块的实际行为、接收侧默认冲突策略、真实 `lrzsz` 双向互通、续传协商、取消后的残留文件及终端恢复。
- 实际采用的终端渲染路径和 Scintilla 版本，以及 CJK、Emoji、IME 的正确性和实际帧率。
- OpenSSH 导入覆盖率、跳板执行顺序、Agent 兼容性，以及 SFTP 和端口转发的并发与断线恢复。
