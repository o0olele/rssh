# UI/UX 精雕优化（会话右键菜单、设置界面、Agent 抽屉与实体入口）

| 元信息 | 值 |
| --- | --- |
| Plan ID | `2026-12-04-ui-ux-polish` |
| 日期 | `2026-12-04` |
| 状态 | `Completed` |
| 负责人 | Architect (Design & Orchestration) / Codex (Implementation) |
| 关联文档 | [产品愿景](../vision.md) · [UI/UX 规范](../ui-ux-spec.md) · [已知问题](../known-issues.md) |

## 1. 背景与目标（Background & Goals）

RSSH 坚持 **Quiet Precision / Craft Terminal** 的克制设计语言，但现有四大高频界面在信息层级、视觉一致性与操作可达性上仍有明显粗糙点：

1. **顶部会话标签右键菜单**：直接套用 `gpui-kit` 默认样式，存在 `14px` 过大字号、无图标、快捷键 `Ctrl+Shift+N` 与主标题同色同字号、`2px` 粗重分隔线、高饱和蓝字悬停以及 `Close Tab` 缺少危险态区分等问题。
2. **设置界面（Settings Modal，特别是 `Agents` 分页）**：仅 `520px` 宽的单栏长滚动表单，页签会随滚动滚出视口，Profile 列表、全局偏好、编辑器表单、保存操作与 ACP 握手结果纵向堆叠；大量控件共用同一强调蓝色，缺乏主次权重；`General` 分页仍使用自绘勾选框与原始按钮。
3. **右侧 Agent 抽屉（Agent Drawer）**：顶部第二行在窄宽下拥挤且 Tooltip 不完整；Profile/Model 下拉与 Hybrid 面板内联在头部，展开即大幅挤压时间线；消息时间线里各类卡片共用相同底色导致层级扁平、已决策卡片残留大块禁用按钮、空态空白；底部附件按钮与上下文芯片容易多行堆叠挤压对话区。
4. **Agent 抽屉缺少实体入口键**：目前仅能通过 `Ctrl+Shift+A` 或 Command Palette 唤出，缺少一目了然的界面实体触发按钮与后台运行/待审批状态提示。

**本期目标**：由架构师统一把控全部视觉与交互规格，在不改变核心业务语义和现有无障碍/窗口测试契约的前提下，对上述四个区域进行系统性 UI/UX 升级，并同步更新双主题（Obsidian Slate / Porcelain Mist）适配与文档规范。

## 2. 非目标与边界（Non-Goals）

- 不改动 SSH 传输层（`rssh-ssh`）、终端渲染引擎（`rssh-terminal`）、ZMODEM 协议（`rssh-zmodem`）或 ACP 协议握手/权限策略本身（`rssh-acp`、`rssh-config` 数据模型保持向后兼容）。
- 不新增底部状态栏重复入口（保持 Zero Toolbar Bloat，仅在顶部标题栏右侧放置一处实体 Agent 入口）。
- 不修改现有会话右键菜单的四项操作语义、顺序与离线禁用条件（保持 `Clone Session` → `Clone into Split Right` → `Clone into Split Down` → 分隔线 → `Close Tab`）。
- 仅在 Windows 平台执行窗口级 UI Automation 验证，其他平台保持编译兼容。

## 3. 架构与接口设计（Architecture & Technical Spec）

### 3.1 顶部会话标签右键菜单（`crates/rssh-app/src/shell.rs`、`theme.rs`）

- **表面与几何**：
  - 菜单容器：`min_w(220px)`、`max_w(280px)`、`rounded(10px)`、`p(5px)`、条目间距 `2px`。
  - 表面与描边：底色 `bg_elevated`，`1px` 细实线描边 `border_subtle_solid`，搭配柔和 `shadow_lg` 层次投影，去除刺眼的 10% 白色外环。
  - 若需兼容 `gpui-kit` 的 `ContextMenu` / `PopupMenu`（含 `Role::Menu` / `Role::MenuItem`、键盘上下导航、`Enter` 执行与 `Esc` 关闭），优先通过自定义菜单项渲染与主题/容器样式覆盖达成；若 `PopupMenu` 内部硬编码了 `2px` 分隔线或无法控制悬停中性底色，可评估在保留相同 `Role::Menu` / `Role::MenuItem` 语义与焦点管理前提下自定义精简菜单浮层，或精确覆写菜单条目内部布局，确保不破坏 `window_tests::clone_session` 的 UIA 断言。
- **顶部来源提示（非可交互说明行，需确保不改变 `MenuItem` 索引）**：
  - 仅在右键后台标签或全场景下于菜单顶部渲染紧凑说明行（`px(8px) py(4px)`）：`6px` 连接状态点 + 截断的标签名（`11px Medium text_muted`）+ 右侧轻量状态文案（如未连接时显示 `Offline`），下方接 `1px border_subtle` 细分隔线。
- **四项菜单行解剖**：
  - 行高 `28px`，`px(8px)`，`rounded(6px)`，字号统一 `12.5px Normal`（与标签栏一致），图标 `14px` Lucide SVG（左对齐，`gap(8px)`）：
    1. `Clone Session`：复制/克隆图标 + 右对齐静音快捷键提示 `Ctrl+Shift+N`（`11px text_muted`，`tabular-nums`，不再继承主字号与主色）。
    2. `Clone into Split Right`：左右分屏图标。
    3. `Clone into Split Down`：上下分屏图标。
    4. **分隔线**：`1px` 细线（`h(1px)`、`mx(6px) my(4px)`、`bg(border_subtle)`），保留 `Close Tab` 前的视觉分组间距。
    5. `Close Tab`：关闭图标，启用危险态视觉语言——常态 `text_secondary`（图标带轻微警示提示或中性），悬停/键盘选中时使用柔和红底（`status_error` 12% 透明）与 `status_error` 文字/图标。
  - **交互态**：普通条目悬停/键盘聚焦使用中性 `bg_hover` + `text_primary`（与壳层按钮语言统一，避免喧宾夺主的大片蓝字）；禁用态统一 `text_muted` 低对比度且无悬停高亮。

### 3.2 顶部标题栏 Agent Drawer 实体触发键（`crates/rssh-app/src/shell.rs`、`main.rs`）

- **落位**：顶部集成标题栏右侧应用控件区，顺序为：`[ + ]`（Quick Connect） · `[ Ctrl+K ]`（Command Palette） · **`[ <Icon> Agent ]`**（Agent Drawer 实体键），与左侧 `Session Rail` 折叠键形成左右对称。使用 `.occlude()` 避免误触标题栏拖拽。
- **视觉与尺寸**：
  - 高 `24px`、`px(8px)`、`rounded(6px)`、`gap(5px)`，`13px` 图标（如 `Bot` 或 `Sparkles`，以 `gpui-kit` 实有 `IconName` 为准）+ `11.5px Medium` 文案 `Agent`。
  - **状态反馈（实时感知 `AppView::agent` 状态）**：
    - 收起且空闲：`bg_elevated`、`1px border_subtle`、`text_secondary`，悬停 `bg_hover` + `text_primary`。
    - 抽屉已展开：`accent_subtle` 底色、`1px` 边框（`accent_primary` 35%）、`accent_primary` 图标与文字。
    - 待审批徽标（`pending_approvals > 0`）：按钮右侧内嵌紧凑琥珀色计数胶囊（`status_connecting` 底/字，如 `1`），即便抽屉收起也能即时提醒审批。
    - 运行中指示（无待审批但处于 `Starting | Running`）：按钮内显示 `6px` 强调色/绿色活跃状态点。
  - **交互与提示**：点击调用 `toggle_agent_drawer(window, cx)`；Tooltip 显示 `Toggle Agent Drawer · Ctrl+Shift+A`（有待审批时追加 `· N pending approval(s)`）。设置无障碍名称，方便窗口自动化测试定位。

### 3.3 设置界面重构（`crates/rssh-app/src/dialogs.rs`、`dialogs/agent_settings.rs`）

- **统一弹窗外壳**：
  - 尺寸升级为 **`780px × 620px`**（`max_w(92%)`、`max_h(88%)`），遮罩 `bg_canvas` 68% 透明，面板 `bg_elevated`、`rounded(12px)`、`1px border_subtle_solid`、`shadow_lg`。
  - **固定顶栏（Pinned Header，高 `52px`，永不随内容滚动）**：左侧 `Settings` 标题（`15px Semibold`）+ 嵌入式分段页签切换器（`General` | `Agents`，外轨 `bg_app` `p(3px)` `rounded(8px)`，选中段 `bg_active`/`bg_elevated` + `text_primary`，彻底告别全蓝按钮）；右侧 `28×28px` 关闭 `×` 图标按钮（Tooltip `Close · Esc`），移除底部与保存竞争权重的蓝色 `Done` 按钮。
- **`General` 分页（分组卡片 + 原生 Switch）**：
  - 居中单栏 `max_w(580px)`，分为 `APPEARANCE`、`TERMINAL`、`TRANSFERS` 三个分组卡片（`bg_sidebar`/`bg_app`，`rounded(10px)`、`1px border_subtle`，行间 `1px` 分隔线）：
    - `Theme`：双选项分段切换器（`Obsidian Slate` | `Porcelain Mist`），附带 `8px` 色卡圆点。
    - `Terminal font ligatures`：使用 `gpui-kit` 原生 `Switch`，附简明副标题说明。
    - `Download folder`：左列标题 + 等宽路径预览（未设置显示 `Ask every time`），右列 `Choose…` 次级按钮。
    - `Always use the download folder`：使用 `gpui-kit` 原生 `Switch`。
- **`Agents` 分页（Master-Detail 左右分栏 + 固定操作底栏）**：
  - **左栏（宽 `228px`，`bg_sidebar`/`bg_app`，右边框 `1px border_subtle`）**：
    - 顶区：`PROFILES` 标题 + `+ New` 轻量按钮。
    - 中区（独立纵滚）：双行导航条目（`px(10px) py(8px) rounded(7px)`），选中态为 `bg_active` + 左侧 `2px accent_primary` 指示条；第一行 Profile 名 + 右侧 `Default`（淡蓝胶囊）或 `Preset`（静音标签）；第二行小号静音展示 Adapter 名与已配置默认模型。新建未保存草稿以临时项高亮显示。
    - 底区（固定 `GLOBAL DEFAULTS` 卡片，`border_t_1`）：紧凑收纳全局默认偏好——`Default profile`（显示当前默认并提供快捷操作）、`Default isolation`（`Strict` | `Hybrid` 紧凑分段切换）、`Auto-approve remote reads`（原生 `Switch`）。
  - **右栏（`flex_1 min_w_0`，`bg_elevated`，三段式 Flex）**：
    - **固定子顶栏**：当前 Profile 名称 + `Preset`/`Custom` 徽标 + 草稿未保存指示点（dirty badge）；右侧 `Set as Default` 轻按钮与 `Reset preset` / `Delete`（内联危险确认条仅替换该操作区）。
    - **独立滚动表单区**（`px(20px) py(16px)`，`gap(16px)`）：
      1. **Identity & Runtime**：`Profile name`、`Adapter`（4 项克制风格分段/网格胶囊，选中态 `bg_active` + `1px border_strong`）、`Executable`（等宽输入）、`Default model`（等宽输入 + 说明文案；有发现目录时展示内嵌 `bg_app` 候选区 `max_h(96px)`，匹配当前草稿值的候选项以强调色描边高亮）。
      2. **Arguments & Environment**：`Arguments` 与 `Environment` 顶部右侧提供 `+ Add` / `+ Variable` / `+ Secret` 轻按钮；参数行与变量行采用**顶对齐**（`items_start`）+ 紧凑 `×` 图标移除按钮（解决多行文本增高时删除键错位），环境变量固定合理列宽（Key 约 `150px` 等宽 + Value `flex_1`），敏感变量带锁形提示图标。
      3. **Security**：`Disable built-in local tools when supported` 卡片行 + 原生 `Switch`。
      4. **ACP Handshake 诊断卡**：切换 Profile 时绑定/校验结果所属草稿（避免串台），成功态以结构化键值呈现协议版本、Agent 信息与 HTTP/SSE 能力标签；失败态以柔和红底错误区 + 可滚动等宽 `stderr` 内嵌终端盒（`max_h(140px)`）呈现。
    - **固定底部操作栏（Pinned Footer，`border_t_1`）**：左侧 `Test ACP Handshake` 次级按钮（测试中禁用并显示 `Testing…`）与就地校验/保存状态反馈（红色错误或绿色 `Saved`）；右侧为整个页面**唯一的实心主按钮** `Save Profile`（`accent_primary`），随时可达。

### 3.4 Agent 抽屉精雕优化（`crates/rssh-app/src/agent_drawer.rs`、`main.rs`）

- **头部紧凑重组**：
  - **第一行**：`7px` 连接状态点 + 截断 `user@host`（补充完整目标与窗格 Tooltip）+ 绑定窗格与活动窗格不同时的静音 `Pane N` 胶囊 + 忙态胶囊（`Starting` / `Running` / `Cancelling` 合并入第一行，省去冗余状态副行）+ 右侧三枚 `24×24px` 图标键（`Settings` 直达 Agents 设置、`+` 新建会话、`×` 收起抽屉）。
  - **第二行**：三枚统一 `24px` 高度与圆角（`6px`）的微浮起触发胶囊——`Profile`（补充完整名称与 Adapter Tooltip + 下拉箭头）、`Model`（有目录时显示，完整名称/分组 Tooltip + 下拉箭头）、`Isolation`（带盾牌/锁图标 + `Strict` / `Hybrid` + 统一向右/下箭头；Hybrid 时使用温和琥珀/红底高亮，一眼识别本地访问风险）。
- **悬浮式下拉与 Hybrid 解锁面板（不再挤压时间线）**：
  - Profile 切换器、Model 分组选择器、Isolation/Hybrid 面板均改为抽屉顶部下方的**悬浮浮层**（`absolute` 定位、`bg_elevated`、`rounded(10px)`、`1px border_subtle_solid`、`shadow_lg`、`max_h(240px)`），展开时覆盖时间线上沿而不压缩消息区高度。
  - **统一 `Esc` 关闭**：按 `Esc` 关闭任意已展开的抽屉浮层（Profile / Model / Isolation），不再仅限 Model。
  - **警告去重**：打开 Hybrid 解锁浮层时隐藏头部紧凑警示条，避免双重红字/黄字叠加。
- **消息时间线视觉分层**：
  - **空态引导（Empty State）**：时间线为空时居中显示克制引导卡（图标徽章 + 标题 + 单行说明）：无连接窗格时提供 `Connect Current Pane` / `Quick Connect`；启动中显示连接目标与模式；就绪时给出简明交互提示。
  - **用户消息**：右侧微缩进（`ml(16px)`）柔和底色气泡（`bg_active` 或微淡 `accent_subtle` + `1px border_subtle`，`rounded(10px)`），顶部嵌入紧凑上下文来源小胶囊。
  - **Assistant 响应**：无外框轻盈流式排版（`px(4px)`），每轮回复顶部以 `11px Medium text_muted` 轻量标注说话者名称，正文行高 `1.5`。
  - **Thinking 折叠块**：去除厚重卡片边框，改为低噪点折叠行，展开后使用 `2px` 左侧引导线 + `12px text_secondary`。
  - **Tool 调用卡片**：单行紧凑技术条（展开箭头 + 工具名 + 右侧状态语义徽章），展开后在 `bg_canvas` 等宽内嵌区展示 `Call ID` 等详情。
  - **内联审批与暂存命令卡片（待处理醒目、已处理紧凑）**：
    - 待审批：`3px` 左侧语义强调条（远端 `accent_primary` / 本地 `status_error`）+ 清晰作用域徽章 + 层次分明的三级按钮（`Allow Once` 主次分明、`Allow in Session` 次级、`Deny` 危险态）。
    - 暂存命令：命令预览置于 `bg_canvas` 等宽暗盒（带静音 `$ ` 前缀），`Fill Terminal` 与 `Ignore` 权重清晰。
    - **已决策 / 已填入 / 已忽略 / 已失效状态**：自动收拢为紧凑的 1–2 行审计摘要条，保留状态徽章并**隐藏失效按钮**，大幅释放时间线阅读空间。
  - **诊断/stderr 区**：底部可折叠警示条，展开使用 `bg_canvas` 限高滚动等宽区。
- **一体化底部输入区（Unified Composer）**：
  - 已附加的上下文芯片行仅在存在芯片时渲染（空时零占位），芯片补充完整来源与移除提示 Tooltip。
  - 统一输入卡片（`bg_elevated`、`rounded(10px)`、`1px border_subtle_solid`）：上方为内嵌式 `2–5` 行自适应 `Textarea`，下方为一体化底栏——左侧紧凑单行附件三键（`+ Sel` / `+ View` / `+ 100L`，带完整中文/英文操作 Tooltip，窄宽 `280px` 也不换行），右侧发送/停止按钮（`Send` 主色按钮 / 运行中切换为柔和红态 `Stop` 按钮）与精简快捷键提示。

## 4. UI/UX 规范对齐

严格对齐并在落地后同步更新 [UI/UX 规范](../ui-ux-spec.md) 以下章节：

- [§2 空间与窗口布局](../ui-ux-spec.md#window-layout)：补充标题栏右侧 `Agent` 实体切换键及其活跃/待审批状态指示。
- [§3.6 Agent 抽屉](../ui-ux-spec.md#agent-drawer)：更新悬浮选择器、空态引导、已决策卡片紧凑态与一体化输入区规范。
- [§3.7 Settings Modal](../ui-ux-spec.md#agent-settings)：更新固定顶栏分段导航、General 分组 Switch 与 Agents Master-Detail 双栏布局及固定保存底栏。
- [§4 色彩 Token](../ui-ux-spec.md#color-tokens) 与 [§5 字体排版与间距](../ui-ux-spec.md#typography)：全量复用 `RsshTokens` 与 `4px` 栅格，严禁引入硬编码脱离主题的色值，保证 Obsidian Slate 与 Porcelain Mist 双主题协调。

## 5. 拆解任务清单（Task Breakdown）

- [x] **阶段 1：顶部会话右键菜单 & 标题栏 Agent 实体入口**
  - 重构 `shell.rs` 中会话标签右键菜单样式（图标、静音快捷键、`1px` 细分隔线、中性悬停、`Close Tab` 危险态、顶部来源说明与 `10px` 表面），确保兼容 `window_tests::clone_session`。
  - 在 `shell.rs` 标题栏右侧新增状态感知的 `Agent` 实体触发按钮（含展开态高亮、运行指示点、待审批计数徽标与 Tooltip），接入 `toggle_agent_drawer`。
- [x] **阶段 2：Settings Modal（General & Agents Master-Detail 重构）**
  - 升级 `dialogs.rs` 弹窗外壳为 `780×620px` + 固定顶栏分段页签（`General` | `Agents`）+ 右上角关闭键。
  - 重构 `General` 分页为三组卡片 + 主题分段器 + 原生 `Switch`。
  - 重构 `dialogs/agent_settings.rs` 为 Master-Detail 双栏（左侧 Profile 列表 + 固定 `GLOBAL DEFAULTS`；右侧固定 Profile 顶栏 + 分组滚动表单 + 顶对齐参数/环境变量行 + 结构化 ACP 握手卡 + 固定底部 `Test ACP Handshake` / `Save Profile` 操作栏），处理草稿未保存标识与握手结果隔离。
- [x] **阶段 3：Agent Drawer 全面视觉与交互升级**
  - 重构 `agent_drawer.rs` 头部双行紧凑布局（合并忙态胶囊、补全 Tooltip、直达设置图标、统一三枚下拉胶囊与 Hybrid 高亮）。
  - 将 Profile / Model / Isolation 面板改造为抽屉内悬浮浮层，并统一接入 `Esc` 关闭与警告去重。
  - 升级消息时间线（空态引导、用户/Assistant/Thoughts/Tool/Approval/Staged Command/Diagnostics 差异化视觉层级，以及已决策/失效卡片紧凑收拢）。
  - 重构底部为一体化 Composer 卡片（条件渲染芯片行 + 底部紧凑 `+ Sel`/`+ View`/`+ 100L` 与 Send/Stop 控件）。
- [x] **阶段 4：验证、文档与测试补齐**
  - 补充/更新单元测试与 Windows 窗口自动化测试（覆盖标题栏 Agent 实体按钮点击开关、右键菜单回归、Settings 保存与默认模型测试、Agent Drawer 浮层 Esc 关闭）。
  - 同步更新 `docs/ui-ux-spec.md`、`CHANGELOG.md`、本计划完成记录（以及必要时的 `docs/known-issues.md`）。

## 6. 验收标准与验证方式（Acceptance Criteria & Verification）

1. **顶部会话右键菜单**：
   - 双主题下菜单具备图标、`12.5px` 排版、静音 `Ctrl+Shift+N`、`1px` 细分隔线、中性悬停态与 `Close Tab` 红态悬停。
   - `window_tests::clone_session` 全部通过（四项顺序、分隔间距、离线禁用、后台标签操作、双主题、`Esc` 关闭）。
2. **Agent Drawer 实体键**：
   - 顶部标题栏右侧可见 `Agent` 实体按钮，点击可展开/收起 Agent Drawer，展开态呈高亮激活态，存在待审批或运行态时显示清晰状态提示。
   - 不影响标题栏窗口拖拽与标签横向滚动。
3. **Settings Modal**：
   - 滚动内容时顶栏 `General` / `Agents` 分段导航与 `Agents` 底部 `Save Profile` / `Test ACP Handshake` 操作栏始终固定可见。
   - `Agents` 左右分栏清晰，Profile 切换、默认模型候选高亮点击、敏感凭据保存/替换、ACP 握手结果展示均正常且无跨 Profile 串台。
   - `General` 分页主题切换、下载目录、复选 Switch 均即时生效。
4. **Agent Drawer**：
   - `280px` 最小宽度与 `360px` 默认宽度下，头部控制条与底部输入区均无错位或多余换行；展开 Profile/Model/Isolation 浮层不挤压时间线，且按 `Esc` 均可关闭。
   - 空态有清晰引导；各类消息卡片层级分明；已审批/已填入/已忽略卡片紧凑展示无多余禁用按钮。
5. **构建与自动化测试（在 VS x64 Developer 环境执行）**：
   - `cargo check -p rssh-app` 无错误与新增告警。
   - `cargo test -p rssh-app --lib` 通过。
   - Windows 窗口测试：`cargo test -p rssh-app --test ...` 或现有 `window_tests` 对应模块（`clone_session`、`agent`、`forms`）全部通过。
6. **人工实测**：在 Obsidian Slate 与 Porcelain Mist 两种主题下，分别验证右键菜单、点击标题栏 Agent 按钮开关抽屉、窄宽/宽屏拖拽抽屉、Settings 双分页编辑保存与 ACP 握手测试。

## 7. 风险与回滚策略（Risks & Mitigations）

| 风险 | 影响 | 缓解措施 |
| --- | --- | --- |
| `gpui-kit` `PopupMenu` 内部样式封装限制自定义分隔线或悬停色 | 右键菜单部分细节无法仅靠主题 Token 调整 | 派发实现前由 Codex 核查 `PopupMenu` 扩展点；若需轻度自绘浮层，必须保留 `Role::Menu` / `Role::MenuItem`、焦点恢复与键盘导航，确保 `window_tests::clone_session` 全绿。 |
| `window_tests::agent` 依赖既有 Settings 控件 ID 或交互路径 | 重构 Settings 布局可能导致窗口测试找不到原触发点 | 保留或显式对齐测试调用的内部测试入口与元素语义，完成后跑全量 `window_tests` 验证。 |
| 抽屉内绝对定位浮层在 `280px` 窄宽或长模型列表下的裁剪/遮挡 | 浮层越界或无法滚动 | 为浮层显式设置 `inset_x(px(8.0))`、`max_h(px(240.0))`、内部独立纵滚与点击外部收起（backdrop/mouse-down-out）。 |
| 当前 Git 仓库尚无初始提交 | 无法直接用 `git checkout` 按 commit 回滚 | 改动聚焦于 `crates/rssh-app/src/{shell.rs,dialogs.rs,dialogs/agent_settings.rs,agent_drawer.rs,main.rs,theme.rs}` 及对应测试/文档，改动边界清晰、分阶段独立验证。 |

## 8. 完成记录（Completion Log）

- 完成日期为 `2026-12-04`。
- 在 VS x64 开发环境中，`cargo check -p rssh-app` 和 `cargo check -p rssh-app --tests` 均通过，零告警。`rssh-app` 的测试位于二进制目标，`cargo test -p rssh-app --bin rssh-app -- --skip window_tests` 通过 26 项，1 项依赖 OpenSSH/lrzsz 夹具的用例按原标记忽略。`cargo test -p rssh-app window_tests -- --test-threads=1` 通过 15 项。
- §3.1–§3.4 通过静态核查。Windows 窗口测试覆盖双主题菜单与抽屉、`Esc` 消费顺序、标题栏按钮和状态、`280px` / `360px` 输入区布局，以及 Settings 草稿与诊断隔离。应用默认资源中的四个目标图标和内嵌的 Lock、Shield 均通过 SVG 栅格化验证。
- 已同步 [UI/UX 规范](../ui-ux-spec.md) 与 [CHANGELOG](../../CHANGELOG.md)。

### 二轮精修复测（2026-12-04）

- 统一抽屉选择器排版，更新两种隔离卡片与 Hybrid 目录选择入口，补齐时间线拖选和复制。Agents 设置新增分组表单、独立滚动的 Provider 模型列表和 stderr，以及 ACP 握手结果自动滚动。
- 新增 3 项 Windows 窗口回归，覆盖交错 Provider 归组、列表滚动边界与选择清空，时间线剪贴板文本与终端焦点隔离，以及隔离页签、操作按钮和警示位置切换。
- 在 `vcvars64.bat` 初始化的 VS x64 环境中，确认 MSVC `link.exe` 优先。应用与测试目标检查均通过，零告警。非窗口测试通过 26 项、失败 0 项，原有 OpenSSH／lrzsz 夹具测试忽略 1 项。窗口测试通过 18 项、失败 0 项。
- 已回写本轮交互规格与变更条目。 [UI/UX 规范](../ui-ux-spec.md) · [CHANGELOG](../../CHANGELOG.md)
