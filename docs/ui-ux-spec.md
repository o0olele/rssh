# RSSH UI/UX 与视觉设计规范

<a id="design-principles"></a>

## 1. 设计理念

**Quiet Precision / Craft Terminal**。深色优先，使用低眩光的层次化表面。去工具栏噪音（Zero Toolbar Bloat），采用渐进式披露与键盘优先的交互。

<a id="window-layout"></a>

## 2. 空间与窗口布局

| 区域 | 尺寸与行为 |
| --- | --- |
| 集成式标题栏与会话标签栏 | 高 `38px`，采用无边框原生 Windows 窗口及自定义窗口控制按钮。标签高 `28px`、圆角 `6px`、最大宽 `200px`，包含 `6px` 连接状态圆点与标题，悬停时显示关闭 `×`。右侧依次提供 `+` 快速连接、`Ctrl+K` Command Palette 和 `Agent` 抽屉切换键。Agent 键以强调色标记展开态，待审批时显示琥珀色计数，其余启动或运行期间显示 `6px` 活跃点。 |
| 左侧会话栏（Session Rail） | 默认宽 `248px`，可拖拽至 `200px–340px`，按 `Ctrl+B` 折叠或展开，焦点模式下自动收起。包含顶部实时模糊搜索框、分组折叠树、连接标签色彩条与最近连接。 |
| 终端画布 | Agent 抽屉收起时沿用原有布局（占视口 `85%+`），展开时占据中部剩余空间。内边距 `10px 12px`。支持递归横向与纵向分屏，分割线为 `1px` 低对比度细线，悬停或拖拽时高亮。非活动分屏的光标呈空心线框，活动分屏顶部显示克制的 `2px` 强调色指示条（`#5B9BFF`）。 |
| 右侧 Agent 抽屉（Agent Drawer） | 默认收起，展开时停靠在中部行右侧。默认宽 `360px`，通过左侧拖拽调整至 `280px–560px` 并记住宽度。窄窗口按扣除可见会话栏后的可用宽度显示，保留已保存宽度。以 `1px` 的 `border.subtle` 分隔终端，两种主题沿用既有色彩 Token 和 `4px` 栅格。 |
| 底部状态栏（Status Footer） | 高 `26px`，使用等宽数字（`tabular-nums`）。显示连接状态圆点与 `user@host`（或跳板链路标识）、延迟/状态、进行中的 ZMODEM 传输胶囊（平时隐藏）、终端尺寸 `Cols×Rows`、同步输入通道徽章（启用时显示）及快捷命令开关。当前连接承载多个终端窗格通道时，在 `user@host` 旁显示等宽通道数胶囊（例如 `2 ch`），使用 `bg.hover` / `text.secondary`。悬停显示 `2 SSH channels sharing 1 connection`，通道数随状态更新。 |

**终端优先布局**。按当前终端字体的实际字宽和左右内边距计算单个终端 80 列所需宽度。两栏同时停靠会低于该宽度时暂时收起会话栏，`Ctrl+B` 或标题栏按钮可浮动打开，`Esc` 收起。必要时限制 Agent 的实际宽度，最窄仍为 `280px`。当窗口连 80 列和最小抽屉也无法同时容纳时，终端使用全部剩余宽度。窗口变宽或抽屉收起后重新应用原来的显示偏好与宽度。分屏共享终端区的列宽预算。

**会话辨识**。同名终端的标题、右键菜单、命令面板、传输来源和 Agent 绑定提示共用显示名（如 `API · 2`）。编号按创建顺序分配，只有一个同名窗格时省略。悬停标签查看完整地址、端口与状态。标签内任一分屏有活跃传输时显示方向箭头。会话栏用连接圆点表示已连接的配置，背景仅标记当前活动项。

会话标签右键菜单以 `220–280px` 的抬高表面显示来源标签与连接状态。四项操作保持既定顺序，采用 `12.5px` 文案和 `14px` 图标。克隆快捷键使用 `11px` 静音等宽数字，`Close Tab` 前用 `1px` 细线分组，悬停和键盘选中时呈红态。菜单支持方向键与回车，`Esc` 优先关闭菜单并恢复原焦点。

<a id="progressive-overlays"></a>

## 3. 渐进式浮层组件

<a id="command-palette"></a>

### 3.1 Command Palette

`Ctrl+K` 或 `Ctrl+Shift+P` 打开居中悬浮模态。宽 `560px`、圆角 `12px`，带 `1px` 内高光描边。支持快速连接主机、切换标签或分屏、触发 `rz`/`sz`、执行快捷命令及切换主题。活动窗格已连接时提供 `Clone Session`，复用已认证的 SSH 连接打开独立终端。

结果按打开的终端（含各分屏）、最近连接、保存的会话、显式快速连接目标、终端命令、通用命令分组。最近连接合并快速连接历史，已展示的配置不在保存的会话中重复。模糊匹配高亮显示命中的字符。鼠标滚轮连续浏览，方向键跨组移动并跳过标题，回车定位或执行，输入改变时选中首项并回到顶部。

| Agent 命令 | 操作 |
| --- | --- |
| `Toggle Agent Drawer` | 展开或收起 Agent 抽屉。 |
| `Switch Agent Profile` | 展开抽屉并打开 Profile 切换器。 |
| `Switch Agent Model` | 展开抽屉。空闲会话已有模型目录时打开模型选择器，目录尚未可用或会话忙碌时显示简短提示。 |
| `Send Selection to Agent` | 将已连接目标窗格的选区添加到消息草稿。无可用选区时显示提示。 |
| `Send Visible Terminal to Agent` | 将已连接目标窗格的可见终端文本添加到消息草稿。无可用窗格时显示提示。 |
| `Manage Agents` | 打开 Settings Modal 的 `Agents` 分页。 |

<a id="terminal-search"></a>

### 3.2 终端内搜索胶囊

`Ctrl+Shift+F` 或 `Ctrl+F` 打开搜索胶囊，叠加在活动终端右上角，保留终端行的布局空间。包含输入框、命中计数（如 `3 / 18`）、大小写与正则开关，以及上下导航箭头。按 `Esc` 关闭。

<a id="zmodem-transfer"></a>

### 3.3 ZMODEM（`rz`/`sz`）传输

传输进度使用非阻塞浮层。触发 `sz` 或 `rz` 后优先调用原生文件或目录对话框。启用固定下载目录时直接落盘并提示。

- **Transfer HUD**。仅前台窗格的活跃传输停靠在终端区域右下角，位于状态栏上方，避开 Agent 输入区。卡片宽度上限 `360px`、圆角 `10px`，包含方向图标与标签（`↑ Upload rz` / `↓ Download sz`）、文件名、批处理进度（如 `2 of 5`）、`3px` 平滑进度条、实时速率（`MB/s`）及剩余时间（ETA）。终端聚焦时 `Esc` 或 `Ctrl+C` 只取消该终端的传输。状态栏传输胶囊优先显示后台任务的方向、来源和进度，点击定位来源窗格，多任务时可依次切换。已连接时显示 `Download (sz)` 与 `Upload`，默认下载目录在设置中管理。
- **文件冲突决策弹窗**。并排对比本地与远端文件的大小及修改时间，提供 `Overwrite`、`Resume`、`Rename`、`Skip` 胶囊按钮及 `Apply to all in batch` 复选框。
- **完成通知**。使用轻量化 Toast，附 `Reveal in Explorer` 与 `Copy Path` 快捷操作。终端无缝恢复交互，界面无协议乱码残留。

<a id="launchpad"></a>

### 3.4 欢迎空状态（Launchpad）

居中展示快速连接栏，支持直接输入 `user@host -p 22`。最近连接以卡片网格展示，最多 6 项。提供一键 `Import from ~/.ssh/config` 按钮。

<a id="host-key-verification"></a>

### 3.5 主机密钥校验弹窗

清晰展示 Host、算法（如 `ED25519`）及等宽字体的 SHA-256 指纹块。首次遇到未知主机时使用蓝/琥珀色提示。指纹变更时使用醒目的红色高危警示横幅，提示疑似 MITM。

<a id="agent-drawer"></a>

### 3.6 Agent 抽屉

- **目标与会话**。第一行显示连接圆点、`user@host`、非活动绑定窗格标记与忙态，右侧提供 Agent 设置、新建会话和收起键。第二行的 Profile、Model、Isolation 触发器统一使用 `24px` 高度和文字样式。三种弹层互斥，覆盖时间线顶部，高度不超过 `240px`，可按 `Esc` 关闭。
- **模型选择**。模型目录可用时显示已确认的名称，悬停查看完整名称与 provider。列表按 provider 分组并标记当前模型。空闲时切换模型保留对话、终端绑定与会话授权。启动、运行或取消期间禁用切换，失败时保留上次确认的模型并提示原因。
- **隔离模式**。新建会话默认从 `Strict Remote` 开始。隔离浮层提供 `Strict Remote` 和 `Hybrid` 页签，主操作随页签切换为 `Start Strict Remote` 或 `Unlock Hybrid`。浮层打开时隐藏头部琥珀色警示。适配器可运行内置本地工具时，Strict Remote 卡片内显示该警示。Hybrid 卡片集中展示本地访问风险，用户可输入本地绝对目录或通过 `Browse…` 打开原生目录选择器，再显式解锁。切换 Profile 或隔离模式会建立新 ACP 会话并重新授权。
- **消息时间线**。空态按未连接、启动中与就绪给出引导。用户消息使用带上下文标记的缩进气泡，Assistant 响应使用流式正文。思考、工具详情与 stderr 按需展开。工具卡片收起时保留标题和状态。可用鼠标拖选正文、已展开的详情和诊断文本。时间线聚焦时，`Ctrl+C` 和 `Ctrl+Shift+C` 原样复制选区，终端输入和传输取消由终端焦点处理。用户消息、每轮 Assistant 响应、暂存命令和 stderr 提供一键复制。
- **内联审批与暂存命令**。待审批卡以 `accent.primary` 标记远端作用域，以 `status.error` 标记本地作用域。暂存命令使用等宽预览，复制内容为命令原文，屏幕上的 `$ ` 仅作提示。命令可忽略或填入原绑定窗格，再由用户在终端回车提交。已决策、已填入、已忽略和已失效的卡片收拢为带状态的简短审计摘要，隐藏失效操作。
- **消息输入**。输入提示标明目标会话。绑定与当前窗格不一致时在输入框上方显示来源，`Go to pane` 返回原绑定窗格，保留草稿和授权。上下文芯片仅在已有附件时显示，可查看来源并移除。一体化输入卡片上方为自适应多行文本区，底栏在 `280px` 宽度下仍单行显示 `+ Sel`、`+ View`、`+ 100L` 与发送或停止按钮。宽度达到 `400px` 时显示 `+ Selection`、`+ Viewport` 和 `+ 100 lines`。

<a id="agent-settings"></a>

### 3.7 Settings Modal

设置面板以 `780×620px` 为基准并随小窗口缩放。固定顶栏提供 `General` / `Agents` 分段导航和关闭键。`General` 按外观、终端和传输分组，使用主题分段器与原生 Switch。

`Agents` 左侧为滚动 Profile 列表和固定的全局默认偏好，右侧为当前 Profile 的固定顶栏、独立滚动表单和固定操作栏。顶栏标识草稿修改，底栏始终保留 `Test ACP Handshake` 与 `Save Profile`。表单使用分组卡片，Adapter 采用 `2×2` 网格，环境变量列头与输入字段对齐。敏感环境变量通过系统凭据存储管理。

`Default model` 支持手动输入。已发现的候选按 Provider 分组，显示在最高 `136px` 的独立滚动列表中。点击候选填入模型 ID，当前候选显示选中态。新建会话使用已保存的 Profile 默认模型。`Clear` 清空草稿值，保存空值后新建会话使用 Agent 默认模型。列表在滚动边界继续消费滚轮事件，外层表单保持当前位置。

ACP 握手测试无需 SSH 连接，结果只绑定发起测试时的 Profile 草稿。结果到达时表单自动滚至诊断卡。成功时显示协议版本、Agent 信息与 HTTP/SSE 能力，失败时显示错误和独立滚动的 stderr。stderr 内的滚轮事件由其滚动区域消费。

<a id="color-tokens"></a>

## 4. 色彩 Token

色彩 Token 映射至 `gpui-kit` 的 `Theme`。

### 4.1 Obsidian Slate（Dark Default）

| Token | 值 |
| --- | --- |
| `bg.canvas` | `#0D0F13` |
| `bg.app` | `#11141A` |
| `bg.sidebar` | `#141820` |
| `bg.elevated` | `#1A1F2B` |
| `bg.hover` | `#222836` |
| `bg.active` | `#272F40` |
| `border.subtle` | `rgba(255, 255, 255, 0.06)`，实色回退 `#232938` |
| `border.strong` | `rgba(110, 168, 254, 0.45)` |
| `text.primary` | `#E6EDF5` |
| `text.secondary` | `#94A3B8` |
| `text.muted` | `#5B677A` |
| `accent.primary` | `#5B9BFF`，hover `#78AEFF` |
| `accent.subtle` | `rgba(91, 155, 255, 0.14)` |
| `status.connected` | `#34D399` |
| `status.connecting` | `#FBBF24` |
| `status.error` | `#F87171` |
| `status.transfer` | `#38BDF8` |

#### Terminal ANSI 16 色板（Obsidian Vibrant）

| Normal | 值 | Bright | 值 |
| --- | --- | --- | --- |
| Black | `#1E2430` | BrightBlack | `#475569` |
| Red | `#F87171` | BrightRed | `#FCA5A5` |
| Green | `#4ADE80` | BrightGreen | `#86EFAC` |
| Yellow | `#FACC15` | BrightYellow | `#FDE047` |
| Blue | `#60A5FA` | BrightBlue | `#93C5FD` |
| Magenta | `#C084FC` | BrightMagenta | `#D8B4FE` |
| Cyan | `#2DD4BF` | BrightCyan | `#5EEAD4` |
| White | `#CBD5E1` | BrightWhite | `#F8FAFC` |

### 4.2 Porcelain Mist（Light）

| Token | 值 |
| --- | --- |
| `bg.canvas` | `#FAFBFD` |
| `bg.app` | `#F2F4F8` |
| `bg.sidebar` | `#ECEFF5` |
| `bg.elevated` | `#FFFFFF` |
| `border.subtle` | `#E2E8F0` |
| `text.primary` | `#0F172A` |
| `text.secondary` | `#475569` |
| `accent.primary` | `#2563EB` |

<a id="typography"></a>

## 5. 字体排版与间距

采用 `4px` 基准栅格。

- UI 字体栈依次为 `Segoe UI Variable`、`Inter`、`Microsoft YaHei UI`、system sans-serif。标签为 `12.5px Medium`，分组标题为 `11px SemiBold uppercase +0.04em`，会话项为 `13px`（副标题为 `11.5px` 等宽），状态栏为 `11.5px tabular-nums`。
- 终端字体栈依次为 `JetBrains Mono`、`Cascadia Mono`、`Consolas`，CJK 回退为 `Microsoft YaHei` / `Sarasa Mono SC`。默认字号 `13.5px`，行高 `1.38`，支持连字开关与字号缩放。
- 侧栏条目内边距 `6px 10px`、圆角 `6px`、间距 `2px`。

<a id="windows-keyboard-shortcuts"></a>

## 6. Windows 键盘优先快捷键

| 快捷键 | 操作 |
| --- | --- |
| `Ctrl+K` / `Ctrl+Shift+P` | Command Palette |
| `Ctrl+Shift+A` | 折叠/展开 Agent 抽屉，由应用层消费按键 |
| `Ctrl+B` | 折叠/展开会话侧栏 |
| `Ctrl+Shift+T` | 新建标签/快速连接 |
| `Ctrl+Shift+N` | Clone Session，在来源标签右侧打开克隆标签 |
| `Ctrl+W` | 关闭活动分屏/标签 |
| `Ctrl+Shift+D` | 向右分屏，活动窗格已连接时复用 SSH 连接 |
| `Ctrl+Shift+E` | 向下分屏，活动窗格已连接时复用 SSH 连接 |
| `Alt+Arrow` | 切换分屏焦点 |
| `Ctrl+Tab` / `Ctrl+1..9` | 切换标签 |
| `Ctrl+Shift+F` | 终端内搜索 |
| `Ctrl+Shift+U` / `Ctrl+Shift+Y` | 手动 ZMODEM 上传（`rz`）/ 下载（`sz`） |
| `Ctrl+Shift+C` / `Ctrl+Shift+V` | 复制 / 粘贴 |
| `Ctrl+=` / `Ctrl+-` / `Ctrl+0` | 字号缩放 |
| `Enter` / `Shift+Enter` | 在 Agent 输入区发送消息 / 换行 |
| `Esc` | 会话标签菜单、模态与浮层优先关闭。之后按焦点处理，仅在 Agent 抽屉聚焦时取消轮次，终端内优先关闭搜索，再取消当前传输。 |
