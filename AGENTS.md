# RSSH 协作指南

RSSH 是基于 Rust 与 `gpui-kit` 的现代化 SSH 客户端，优先支持 Windows，面向跨平台。

## Spec-Driven Development

1. 开发新功能或进行重大重构前，严格套用计划模板，在 `docs/plans/` 创建 `YYYY-MM-DD-feature-name.md`，初始状态设为 `Awaiting Approval`。必须获得用户明确确认后方可编写功能代码。 [计划模板](docs/PLANS.md)
2. 任务验收完成后，自动将对应计划状态更新为 `Completed`，补充完成日期与验收摘要，并同步更新 [CHANGELOG.md](CHANGELOG.md)。有新增或已解决的已知问题时，同步更新 [已知问题](docs/known-issues.md)。

## UI/UX 设计约束

所有界面与交互必须严格遵循架构师定义的视觉 Token、布局尺寸、字体和交互。保持低噪音表面与渐进式披露，禁止自行调整视觉基线或引入传统重工具栏、高噪音边框。 [UI/UX 规范](docs/ui-ux-spec.md)

## 技术基线与构建

- 锁定 `gpui-kit 0.12.0`（`gpui-pre =0.3.15`）、`russh 0.65.4`、`alacritty_terminal 0.26.0`、`tokio 1.54.1`。禁止混入 `gpui 0.2.2`，避免 GPUI 类型身份冲突。应用项目保留 `Cargo.lock`。
- Windows 构建必须在通过 `vcvars64.bat` 初始化的 VS x64 开发者环境运行，确保 MSVC 链接器优先于 Git 的 `link.exe`。
- 使用环境配置的 Cargo 产物目录。禁止传入 `--target-dir`、覆盖 `CARGO_TARGET_DIR` 或 `CARGO_BUILD_BUILD_DIR`，也禁止为重试新建编译目录。
- 日常改动先跑 `cargo check -p <受影响的包>`，需要验证行为时跑对应测试。沿用项目约定的 toolchain、profile、features 和 target，仅在任务需要时扩大验证范围或切换配置。
- 如需构建 C++，每个工作区只使用一个 CMake 构建目录，沿用已指定或约定的目录、缓存、产物、生成器、工具链、架构与构建选项。仅首次构建时初始化目录，多配置生成器在同一目录通过 `--config Debug` 或 `--config Release` 选择配置。
- C++ 日常变更先增量编译受影响目标，按需运行对应测试。开发、测试、临时验证与重试均在同一构建目录，禁止为单项任务新建 `build-*`、`out-*` 或其他构建目录。失败后排查原因再重试，确认缓存或产物有问题时只清理受影响的生成文件。

## Workspace 职责索引

| Crate | 职责 |
| --- | --- |
| `rssh-app` | GPUI 应用外壳、视图和交互，协调会话、终端及传输。 |
| `rssh-ssh` | SSH 连接与认证、主机密钥校验、PTY 和通道生命周期。 |
| `rssh-terminal` | 终端状态、字形和选区，提供自定义 GPUI `TerminalElement`。 |
| `rssh-zmodem` | 原生 ZMODEM `rz`/`sz` 协议与传输状态。 |
| `rssh-config` | 会话与分组配置、OpenSSH 导入、凭据存储。 |

## 文档入口

- [产品愿景与架构蓝图](docs/vision.md)
- [架构师 UI/UX 规范](docs/ui-ux-spec.md)
- [SDD 计划模板](docs/PLANS.md)
- [已知问题与前置技术风险](docs/known-issues.md)
- [变更日志](CHANGELOG.md)
