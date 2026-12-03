# 基础工程与 Phase 1 MVP

| 元信息 | 值 |
| --- | --- |
| Plan ID | `2026-12-02-foundation-and-mvp` |
| 日期 | `2026-12-02` |
| 状态 | `In Progress` |
| 负责人 | RSSH Team (Orchestrator + Codex) |
| 关联文档 | [产品愿景](../vision.md) · [UI/UX 规范](../ui-ux-spec.md) · [已知问题](../known-issues.md) · [WindTerm 2.6.0 REA](../research/windterm-2.6.0-rea-report.md) |

## 1. 背景与目标（Background & Goals）

完成 Windows 优先的 Phase 1 MVP。用户可从 Launchpad 快速连接或导入 OpenSSH 会话，通过密码或私钥进入可分屏的 SSH 终端，并在当前终端完成原生 ZMODEM 上传和下载。

- 建立 5-crate Cargo Workspace 与 Windows x64 构建基线。
- 用 `gpui-kit 0.12.0` 和 `Obsidian Slate` 交付集成式标题栏、会话标签、可折叠 Session Rail、Launchpad、Status Footer 和 Command Palette。
- 交付 SSH 认证与 `known_hosts` 校验、PTY、GPU 终端网格、复制粘贴、标签和横竖分屏。
- 交付会话增删改、分组、最近连接、`keyring` 凭据存储及 `~/.ssh/config` 导入。
- 交付 ZMODEM `rz` / `sz` 双向传输、批量进度、右下角 Transfer HUD、文件冲突决策、取消和完成通知。

## 2. 非目标与边界（Non-Goals）

- Phase 2 交付终端搜索、关键词高亮、OSC 133/7 命令集成、Quick Snippets、同步输入、ProxyJump 多跳与 Windows Agent 接入。MVP 的快捷命令和同步输入相关呈现随对应能力上线。
- Phase 3 交付 SFTP 与端口转发，复用通用传输模型。Phase 4 交付便携加密保险库、主题生态、锁屏及 macOS/Linux 打磨。
- MVP 的发布验证面向 Windows x64。客户端的运行路径仅依赖内置协议实现和系统设施，远端 `lrzsz` 用于互通验收。

## 3. 架构与接口设计（Architecture & Technical Spec）

| Crate | 职责与边界 |
| --- | --- |
| `rssh-app` | `gpui-kit 0.12.0` / `gpui-pre =0.3.15` UI、主题映射、命令分发、标签和递归分屏、状态栏、Transfer HUD、Toast。用 GPUI 原生对话框或 `rfd 0.18.0` 承接文件与目录选择。 |
| `rssh-ssh` | 使用 `russh 0.65.4` 和 `tokio 1.54.1` 管理 SSH 握手、密码与私钥认证、`known_hosts` 校验、PTY、窗口大小更新、通道收发和关停。 |
| `rssh-terminal` | `alacritty_terminal 0.26.0` 负责终端状态、网格和滚动缓冲区。自定义 GPUI `TerminalElement` 负责 GPU 绘制、光标、选区、剪贴板与尺寸计算。 |
| `rssh-zmodem` | 封装并补强 `zmodem2 0.7.3`，负责协议识别、文件流、进度、冲突决策、取消和结束后归还终端输入输出。 |
| `rssh-config` | 管理会话、分组和最近连接。用 `keyring 4.2.0` 保存凭据，用 `ssh2-config 0.9.0` 导入可支持的 OpenSSH 条目。 |

- 持久化会话配置、运行中的 SSH 连接、SSH 通道和 UI 视图分别标识。视图通过终端通道接入数据流，关闭一个分屏只释放它拥有的资源。
- Tokio 与 GPUI 经自建有界通道双向传递输入、尺寸变化、连接事件与终端更新。背压与断开行为须可验证。终端字节保持顺序，进度通知可合并。
- 首次未知主机经用户确认后才保存指纹并继续认证。已知指纹变更时提示高危并中止连接。会话配置仅持久化凭据引用。导入配置需要尚未支持的路由功能时须提示并阻止会话自动直连。
- ZMODEM 使用通道级状态机，在握手确认后将协议字节交给传输引擎，完成、取消或失败后恢复终端流。通用传输状态包含方向、文件、批次进度、字节数、速率、ETA、冲突决策和终态，供后续 SFTP 复用。
- 上传对应远端 `rz`，下载对应远端 `sz`。协议边界覆盖 CRC16 回退、跨分片裸 `CAN×5`、ZFIN `OO` 收尾和多文件边界。超过 `4 GiB − 1` 字节的单文件在写入前明确报错，下载路径限制在选定目录内。

## 4. UI/UX 规范对齐

| 页面或状态 | 规范与验收范围 |
| --- | --- |
| 窗口外壳、会话标签、Session Rail、终端画布、Status Footer | 按 [空间与窗口布局几何](../ui-ux-spec.md#window-layout)、[精确色彩 Token](../ui-ux-spec.md#color-tokens) 和 [字体排版与间距](../ui-ux-spec.md#typography) 实现。验收 `Obsidian Slate`、连接状态、侧栏拖拽和折叠、焦点模式、活动与非活动分屏光标及状态栏遥测。 |
| Launchpad | 按 [欢迎空状态](../ui-ux-spec.md#launchpad) 验收直接输入 `user@host -p 22`、最近连接与 OpenSSH 导入入口。 |
| Command Palette | 按 [命令面板](../ui-ux-spec.md#command-palette) 验收快速连接、标签和分屏导航、触发 `rz` / `sz`。主题切换规格以规范为准，MVP 的主题验收以 `Obsidian Slate` 为基线。 |
| 主机密钥校验 | 按 [主机密钥校验弹窗](../ui-ux-spec.md#host-key-verification) 验收未知主机和指纹变更状态，校验 Host、算法及 SHA-256 指纹显示。 |
| ZMODEM | 按 [传输体验](../ui-ux-spec.md#zmodem-transfer) 验收文件或目录选择、固定下载目录、右下角 HUD、进度和状态栏胶囊、四种冲突决策及批量应用、取消和完成 Toast。 |

以 [Windows 键盘快捷键](../ui-ux-spec.md#windows-keyboard-shortcuts) 为准，逐项验收以下 MVP 路径。

- `Ctrl+K` / `Ctrl+Shift+P` 打开 Command Palette，`Ctrl+B` 折叠或展开 Session Rail。
- `Ctrl+Shift+T` 新建标签或快速连接，`Ctrl+W` 关闭活动分屏或标签，`Ctrl+Tab` / `Ctrl+1..9` 切换标签。
- `Ctrl+Shift+D` 向右分屏，`Ctrl+Shift+E` 向下分屏，`Alt+Arrow` 切换分屏焦点。
- `Ctrl+Shift+C` / `Ctrl+Shift+V` 复制与粘贴，`Ctrl+=` / `Ctrl+-` / `Ctrl+0` 缩放字号。
- `Ctrl+Shift+U` / `Ctrl+Shift+Y` 手动触发 `rz` / `sz`。传输期间支持按钮、`Esc` 或 `Ctrl+C` 取消。

## 5. 拆解任务清单（Task Breakdown）

### M1.1 脚手架与构建验证

- [x] 建立 5-crate Workspace、依赖约束和应用 `Cargo.lock`，确认 Windows x64 MSVC 环境的链接器顺序。
- [x] 验证 `gpui-kit` / `gpui-pre` 类型体系、应用窗口入口，以及工作区各 crate 的增量检查。

### M1.2 现代 UI 外壳与会话管理

- [x] 实现双主题、Titlebar、Tabs、Collapsible Session Rail、Launchpad、Status Footer 和 Command Palette。
- [x] 实现会话增删改、分组、最近连接、`keyring` 集成和 OpenSSH 导入，接入配置恢复及导入结果反馈。

### M1.3 SSH 连接与 GPU 终端渲染 / 分屏

- [x] 接入密码和私钥认证、`known_hosts` 校验、PTY 及窗口大小更新、关闭和断开处理。
- [x] 接入 `alacritty_terminal` 和 `TerminalElement`，实现 GPU 网格绘制、ANSI 色板、选区、复制粘贴、缩放、多标签和递归横竖分屏。

### M1.4 ZMODEM `rz` / `sz` 端到端闭环

- [x] 接入双向握手、批量收发、协议分片边界、大小上限、取消和终端恢复。
- [x] 实现原生选择器、固定下载目录、Transfer HUD、冲突弹窗和 Toast，并用 WSL 回环对端的 `lrzsz` 验证双向批量文件内容。
- [ ] 支持仅声明 CRC16 的远端接收端。 [ZMODEM-01](../known-issues.md#active-issues)

## 6. 验收标准与验证方式（Acceptance Criteria & Verification）

| 里程碑 | 通过标准 |
| --- | --- |
| M1.1 | Cargo 识别五个目标 crate，各包检查通过。依赖树中 GPUI 类型仅来自 `gpui-pre 0.3.15`。VS x64 Developer 命令提示符的首个 `link.exe` 为 MSVC 版本，应用可启动。 |
| M1.2 | 布局尺寸、主题 Token、字体、五个外壳区域和 Command Palette 符合规范。会话和分组变更在重启后保留，凭据由系统凭据库保存。OpenSSH 导入支持的连接信息可复用，未支持的配置有可理解的反馈。 |
| M1.3 | 在受控测试主机完成密码和私钥登录，覆盖未知密钥信任、已知密钥重连和变更拒绝。PTY 尺寸随窗口或分屏变化更新，关闭一个分屏后其他分屏继续交互。实测 CJK、Emoji、IME、ANSI 色彩、选区和剪贴板。记录终端滚动和调整窗口时的本机渲染帧率与环境，对照 60–120 fps 目标。 |
| M1.4 | `rz` 和 `sz` 的单文件及批量文件哈希一致。逐项验证 Overwrite、Resume、Rename、Skip、Apply to all in batch，以及用按钮、`Esc` 或 `Ctrl+C` 终止。覆盖 CRC16 回退、跨片 `CAN×5`、ZFIN `OO`、大小上限。SSH 保持连接时，传输结束即恢复交互，终端输出无残留协议字节。SSH 断开时界面回到可重连状态。HUD 和 Toast 按规范呈现。 |

以下验证在用户确认计划、相应里程碑实现后执行。打开 VS x64 Developer 命令提示符，或在 cmd 运行已安装 Visual Studio 的 `VC\Auxiliary\Build\vcvars64.bat` 后切换到仓库。沿用项目 toolchain、profile、features、target 和环境配置的 Cargo 产物目录。

```bat
where.exe link.exe
rustc -vV
cargo metadata --no-deps --format-version 1
cargo check -p rssh-app -p rssh-ssh -p rssh-terminal -p rssh-zmodem -p rssh-config
cargo tree -p rssh-app -i gpui-pre@0.3.15
cargo tree --workspace --prefix none | findstr /B /C:"gpui v"
cargo test -p rssh-config -p rssh-ssh -p rssh-terminal -p rssh-zmodem
cargo run -p rssh-app
```

`findstr` 应无匹配输出，退出码为 `1`。匹配任何 `gpui` 版本都须检查来源，尤其是 `0.2.2`。

实测使用 Windows 客户端与自有或获准的 SSH 测试主机。以 `rssh-test@host.example`、端口 `2222` 为占位值，替换为测试主机实际信息。先在命令提示符用以下命令确认两种登录方式的测试环境，随后在 RSSH 测试会话复现登录、重连与主机密钥变更。

```bat
ssh -p 2222 -o PreferredAuthentications=password -o PubkeyAuthentication=no rssh-test@host.example
ssh -p 2222 -i "%USERPROFILE%\.ssh\rssh_test_ed25519" -o IdentitiesOnly=yes -o PreferredAuthentications=publickey rssh-test@host.example
```

在 Windows PowerShell 中进入空测试目录，创建本地上传样本并计算 SHA-256。

```powershell
Set-Content -Encoding ascii -NoNewline -Path .\rssh-upload-a.bin -Value 'RSSH test upload sample A'
Set-Content -Encoding ascii -NoNewline -Path .\rssh-upload-b.bin -Value 'RSSH test upload sample B'
Get-FileHash -Algorithm SHA256 -Path .\rssh-upload-a.bin,.\rssh-upload-b.bin
```

在 RSSH 的测试会话中执行 `stty size`，在调整分屏前后比较远端行列。进入远端空测试目录，准备两份下载样本及其哈希。第一次运行 `sz` 测单文件，第二次选择另一个空的本地下载目录测批量。第一次运行 `rz` 仅选择 `rssh-upload-a.bin`，再切换远端目录复测批量上传。

```sh
stty size
dd if=/dev/urandom of=rssh-download-a.bin bs=65536 count=16
dd if=/dev/urandom of=rssh-download-b.bin bs=65536 count=32
sha256sum rssh-download-a.bin rssh-download-b.bin
sz rssh-download-a.bin
sz rssh-download-a.bin rssh-download-b.bin
rz
sha256sum rssh-upload-a.bin
mkdir rssh-batch-upload
cd rssh-batch-upload
rz
sha256sum rssh-upload-a.bin rssh-upload-b.bin
printf 'rssh-terminal-ready\n'
```

在 Windows PowerShell 中为单文件和批量下载分别计算 SHA-256，再与远端结果逐一比较。

```powershell
# 单文件下载目录
Get-FileHash -Algorithm SHA256 -Path .\rssh-download-a.bin
# 批量下载目录
Get-FileHash -Algorithm SHA256 -Path .\rssh-download-a.bin,.\rssh-download-b.bin
```

另用受控测试文件复现已存在文件、半完成文件、传输取消与 SSH 断连。连接仍有效时运行 `printf 'rssh-terminal-ready\n'` 验证终端即时恢复。断连用例通过重连测试验证可恢复状态。记录测试主机、远端 `rz --version` 与 `sz --version`、应用构建和验收结果。

## 7. 风险与回滚策略（Risks & Mitigations）

| 风险或触发条件 | 缓解与回滚 |
| --- | --- |
| 默认 PowerShell 命中 Git 的 `link.exe`，或依赖引入第二套 GPUI 类型 | 从 VS x64 环境检查 PATH 和依赖图，在原产物目录重试。回退导致冲突的依赖变更。 |
| 会话导入缺少 `Match` 或令牌展开支持，或配置依赖 `ProxyCommand` | 明确反馈未支持条目，遇到路由语义无法执行时停止自动连接。可删除对应导入条目，来源配置保持原样。 |
| 主机密钥变化，或系统凭据库读写失败 | 终止当前流程并提供错误反馈，恢复上一个可用的会话状态。密钥变更和持久化凭据失败均纳入回归验证。 |
| `zmodem2` 的协议边界、部分文件或超限文件导致半完成状态 | 测试双向协议回归与故障中断。用临时文件或显式保留的续传文件隔离下载，成功验证后再提交最终文件，结束时归还 PTY 字节流。互通阻塞时回退相关变更并重新验证 M1.4。 |
| GPU 终端绘制、IME 或缩放出现平台回归 | 记录 Windows 版本、GPU、DPI、字体和输入法，按 M1.3 用例复现。将问题定位到渲染、输入或视图变更后回退对应提交。 |

## 8. 完成记录（Completion Log）

- `2026-12-02` 完成 M1.1。VS x64 开发者环境优先使用 MSVC 14.38 链接器，工作区使用 Rust 1.100.1。五个 crate 的 `cargo check`、四个库的 `cargo test` 和五个 API 编译探针均通过。依赖树只使用 `gpui-pre 0.3.15` 作为 GPUI 核心，独立 `gpui` 条目数为零。`cargo run -p rssh-app` 成功打开 `RSSH` 主窗口，关闭窗口后正常退出。 [变更日志](../../CHANGELOG.md#unreleased)
- `2026-12-03` 提交 Wave 3 应用集成。VS x64 的 `cargo check --workspace --locked` 与 `cargo test --workspace --locked` 通过，常规测试共 86 项。依赖树确认 GPUI 核心来自 `gpui-pre 0.3.15`，独立 `gpui` 条目为零。`cargo run --locked -p rssh-app` 打开了可响应的 Windows 主窗口，并在收到正常关闭请求后以退出码 0 结束。 [变更日志](../../CHANGELOG.md#unreleased)
- 独立执行的回环互通测试通过，覆盖 Ed25519 首次信任和已知密钥重连、`lrzsz 0.12.21rc` 双向批量传输、上传 SHA-256、下载字节比对及传输后 PTY 输入输出。
- `2026-12-03` 完成视觉精修与依赖清理。VS x64 工作区检查为 0 错误、0 告警，86 项测试通过，1 项需本地 OpenSSH 与 `lrzsz` 的回环测试按默认配置跳过。依赖树确认 `gpui-pre 0.3.15` 且独立 `gpui` 条目为零。`cargo run -p rssh-app --locked` 打开可响应的主窗口，正常关闭后退出码为 0。 [变更日志](../../CHANGELOG.md#unreleased)
- Windows 窗口检查工具的本机管道不可用。待用户完成逐屏视觉检查与远端 SSH 实测，覆盖 CJK/Emoji/IME 输入显示、渲染帧率、传输弹窗交互和旧接收端 CRC16 上传回退。计划继续保持 `In Progress`。
