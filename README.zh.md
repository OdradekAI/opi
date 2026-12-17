# opi

[![CI](https://github.com/OdradekAI/opi/actions/workflows/ci.yml/badge.svg)](https://github.com/OdradekAI/opi/actions/workflows/ci.yml)
[![Crates.io](https://img.shields.io/crates/v/opi-coding-agent.svg)](https://crates.io/crates/opi-coding-agent)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)

Opi 是一个 Rust AI Agent 工具包和终端优先的编程 Agent。你可以把它作为交互式
TUI、单次运行的 CLI、支持 NDJSON/RPC 的自动化进程，或一组可嵌入的 Rust crate
使用。

Opi 延续了 [earendil-works/pi](https://github.com/earendil-works/pi) 所展示的“小核心、
可扩展 harness”设计，但使用自己的 Rust API、TOML 配置和仅追加 JSONL 会话格式。

[English](README.md) | [发布版本](https://github.com/OdradekAI/opi/releases) | [更新日志](CHANGELOG.md)

## 主要特性

- 交互式编程 TUI，支持流式输出、会话与分支导航、模型选择、图片附件、diff、主题和
  终端图片。
- 面向脚本和嵌入方的单次文本、NDJSON 和持久 JSONL RPC 模式。
- 支持 Anthropic、OpenAI、OpenRouter、Mistral、Gemini、Bedrock、Azure OpenAI、
  Vertex AI、GitHub Copilot、OpenAI Codex，以及自定义 OpenAI 兼容 Provider。
- 八个内置编程工具；交互模式与自动化模式采用不同的默认工具集。
- 本地仅追加会话，支持恢复、fork、导出、压缩和崩溃恢复。
- 提供 Provider API、Agent 运行时、终端 UI、编程 harness、命令执行协议和可选进程
  限制能力的 Rust crate。

## 当前状态

`Cargo.toml` 中的 workspace 包版本为 `0.9.0`。当前 checkout 可能包含尚未发布的
变更；在判断发布状态或兼容性前，请查看 [CHANGELOG.md](CHANGELOG.md)。

终端 Agent 已可实际使用。公开 crate 与 wire format 仍处于 0.x 阶段：嵌入 Opi 时
应固定精确版本，并以更新日志记录的协议/API 变更为准。

## 安装

从 crates.io 安装 `opi` 二进制。从源码构建需要 Rust 1.97 或更高版本。

```sh
cargo install opi-coding-agent
opi --version
```

[GitHub Releases](https://github.com/OdradekAI/opi/releases) 为 Linux 和 macOS
的 x64/arm64 以及 Windows x64 提供预编译 `opi` 压缩包。Windows arm64 是
tier-2 目标，其构建失败时可能不发布对应压缩包。下载对应平台的压缩包，并将
`opi` 可执行文件放入 `PATH`。

`opi-sandbox` 是独立的可选产品，不会随 `opi-coding-agent` 安装，也不会链接进
`opi`。

## 快速开始

Opi 的内置默认配置使用 Anthropic。设置一个 Provider 凭据，然后启动 TUI：

```sh
export ANTHROPIC_API_KEY=sk-ant-...
opi
```

PowerShell：

```powershell
$env:ANTHROPIC_API_KEY = "sk-ant-..."
opi
```

运行一次提示词并输出最终答案：

```sh
opi "总结这个仓库。"
```

使用 `provider:model` 语法选择模型：

```sh
opi -m openai:gpt-4o "审查公开 API。"
```

在 TUI 中，可以直接配置基于 OAuth 的 Provider，无需设置环境变量 API key：

```text
/login anthropic
/login github-copilot
/login openai-codex
/login openrouter
/logout <provider>
```

非交互、NDJSON 和 RPC 模式不会启动登录流程；它们只会报告对应 Provider 和
`/login` 修复方式。

## 常用操作

| 目标 | 命令 |
| --- | --- |
| 启动交互式 TUI | `opi` |
| 运行一次提示词 | `opi "PROMPT"` |
| 输出 NDJSON 事件流 | `opi --json "PROMPT"` |
| 减少长 NDJSON 流体积 | `opi --json --json-compact "PROMPT"` |
| 启动 JSONL RPC 进程 | `opi --rpc` |
| 为每次运行捕获不可变证据 | `opi --trace .opi-traces "PROMPT"` |
| 给第一条提示词附加图片 | `opi --image screenshot.png "审查这个 UI"` |
| 列出已配置模型 | `opi --list-models` |
| 检查本地配置与健康状态 | `opi doctor` |
| 生成 shell 补全 | `opi --generate-completion powershell` |

使用 `opi --help` 查看当前完整参数说明。

`--trace PATH` 适用于交互式、非交互文本、NDJSON 和 RPC 模式。`PATH` 是捕获根目录：
每次 prompt、continue、retry 或手动压缩都会创建唯一子目录，其中包含
`evidence.jsonl` 和 `manifest.json`；已 finalized 的运行目录不可变。

### 会话

会话会自动写入仅追加 JSONL 文件。文件可能包含提示词、工具输出、路径和密钥；应像
保护本地开发日志一样保护它们。

```sh
opi --list-sessions
opi --resume <ID>
opi --fork <ID>
opi --delete-session <ID>
opi --export-session <ID_OR_PATH> --output session.md
opi --export-session <ID_OR_PATH> --output session.json --format json
```

导出默认使用 `summary` 脱敏。高级选项包括 `--full-tree`、
`--exclude-tool-output`、`--exclude-thinking` 和
`--redact summary|verbose|none`。

默认会话目录：

| 平台 | 目录 |
| --- | --- |
| Windows | `%LOCALAPPDATA%\opi\sessions\` |
| Linux/macOS | `~/.local/share/opi/sessions/` |

可通过 `OPI_SESSIONS_DIR` 指定其他目录。

## Provider 与模型

配置凭据或 Provider 设置后，运行 `opi --list-models` 查看可用模型。
终端界面和 RPC 在后台检查已配置的 Anthropic、OpenAI、GitHub Copilot
和 OpenAI Codex 公开目录。用 `opi --offline` 或 `PI_OFFLINE=1` 启动时，
目录读取在本地完成。列模型和单次提示也直接读取已保存的聊天目录。
运行 `opi --refresh-models` 可立即检查，追加 `--force` 可在四小时内再次查询。

Copilot 将内置和已保存的公开目录与当前钥匙串账号的聊天清单合并。
`--list-models`、终端模型选择器和 RPC 切换可离线使用该清单。启动 opi 或列模型时，
可自动将 Pi 已保存的 Copilot OAuth 账号迁入系统钥匙串。
仅配置 `COPILOT_GITHUB_TOKEN` 时，opi 使用完整的本地 Copilot 聊天目录，
并将令牌直接发给 Copilot API。
[迁移 Pi Copilot 账号](crates/opi-coding-agent/README.zh.md#迁移-pi-github-copilot-账号)

终端和 RPC 会话会在后台刷新 OpenRouter 账号的模型、限制和价格，也可运行
`opi --refresh-models` 立即检查。离线时读取与当前密钥和 API 端点对应的目录。
有效的 Pi 存量密钥迁入后可直接用于首次请求。[迁移 Pi OpenRouter 账号](crates/opi-coding-agent/README.zh.md#迁移-pi-openrouter-账号)

| 前缀 | 后端 | 默认认证方式 |
| --- | --- | --- |
| `anthropic:` | Anthropic Messages | `ANTHROPIC_API_KEY` 或 `/login anthropic` |
| `openai:` | OpenAI Responses | `OPENAI_API_KEY` |
| `openai-responses:` | OpenAI Responses | `OPENAI_API_KEY` |
| `openrouter:` | OpenRouter | 迁入或经 `/login openrouter` 保存的密钥，其次为 `OPENROUTER_API_KEY` |
| `mistral:` | Mistral | `MISTRAL_API_KEY` |
| `google:` | Gemini | `GEMINI_API_KEY` |
| `bedrock:` | AWS Bedrock Converse | AWS 环境变量或共享 profile 凭据 |
| `azure:` | Azure OpenAI Responses 和 Chat Completions | `AZURE_OPENAI_API_KEY` 和端点或 Azure 资源名 |
| `google-vertex:` | Vertex AI Gemini | Express 使用 `GOOGLE_CLOUD_API_KEY`；ADC 或 `VERTEX_ACCESS_TOKEN` 需要配置 project 和 location |
| `github-copilot:` | GitHub Copilot | 优先使用迁入或经 `/login github-copilot` 保存的 OAuth，其次为 `COPILOT_GITHUB_TOKEN` |
| `openai-codex:` | OpenAI Codex Responses | `/login openai-codex` 和 OS keychain |
| `radius:` | 通过 Pi Messages 访问 Radius | 迁移的 Pi 账号、`/login radius` 或 `RADIUS_API_KEY` |
| 自定义 profile | OpenAI 兼容 Chat Completions | 配置的 `api_key_env` |

OAuth 凭据存储在 Windows Credential Manager、macOS Keychain 或 Freedesktop
Secret Service 中。Opi 不会创建明文凭据文件。

## 配置与项目信任

配置使用 TOML。常用的模型选择优先级如下：

1. `--model`
2. 未传入 `--config` 时的 `OPI_MODEL`
3. 显式 `--config <FILE>` 中的 `model`
4. 已信任项目的 `.opi/config.toml`
5. 用户配置
6. 内置默认值

用户配置路径在 Windows 上为 `%APPDATA%\opi\config.toml`，在 Linux/macOS 上为
`~/.config/opi/config.toml`。Opi 启动时还会加载当前目录的 `.env`；不要提交其中的
凭据。

最小用户配置可以只选择默认模型：

```toml
model = "openai:gpt-4o"

[defaults]
default_project_trust = "ask"
allow_mutating_tools = false
```

项目信任只在启动时解析一次。未信任的项目不会加载 `.opi/config.toml`、项目
package 和资源，也不会注入项目 `AGENTS.md`/`CLAUDE.md`；工具本身不受影响。使用
`--trust` 或 `--no-trust` 可覆盖本次运行。Opi 没有内置 `/trust` 命令，也不会在
会话中途重新加载项目资源。

自定义 Provider profile 和完整配置项请参阅
[编程 Agent crate 指南](crates/opi-coding-agent/README.zh.md)。

## 工具与自动化策略

内置工具包括 `read`、`write`、`edit`、`bash`、`grep`、`find`、`ls` 和
`glob`。

| 模式 | 默认工具 |
| --- | --- |
| 交互式 TUI | `read`、`write`、`edit`、`bash` |
| 非交互 / RPC | `read`、`grep`、`find`、`ls`、`glob` |
| 非交互 / RPC 加 `--allow-mutating` | `read`、`write`、`edit`、`bash` |

使用 `--tools read,grep`、`--no-tools` 或 `--no-builtin-tools` 缩小可用工具集。
`write` 和 `edit` 限制在 workspace 根目录内。`bash` 从 workspace 根目录启动，但
不受路径限制，并以启动用户的操作系统权限运行。

这些设置用于选择 Agent 工具，不是操作系统 sandbox。

## Package 与命令执行

Package 可以提供 skill、prompt fragment、主题、extension 和 `command.execute`
adapter。Extension 可以提供命令与 hook，但其工具贡献目前不会注册到 Reference
Product。

```sh
opi package add <PATH_OR_GIT_URL>
opi package list
opi package doctor
opi package enable <NAME>
opi package disable <NAME>
opi package remove <NAME_OR_SOURCE>
```

可执行贡献经过五个相互独立的状态：Installed、Trusted、Enabled、Selected 和
Permitted。`package add` 只负责安装；第一次执行 `package enable` 时会确认 Package
Trust 并启用贡献。用户执行策略另行决定是否允许每次调用。

Minimal Runtime 默认通过内置 `local` 后端执行 `bash`。
`--execution-strategy fixed|rules|model` 与
`--execution-backend local|ADAPTER_ID` 可以选择已安装的 `command.execute`
adapter。外部 adapter 一旦被选中，任何 adapter 或协议失败都会 fail-closed，绝不
回退到本地执行。

原核心 `[sandbox]`、`--sandbox` 和 `--sandbox-require` 设置已经移除。
`opi-sandbox` 是可选的独立 SDK/CLI 和原生进程限制协议后端。它只依赖
`opi-protocol`；`opi` 二进制不会链接它。

官方 `opi-sandbox` 产物只面向 Linux 和 macOS。Windows 仅提供 L0 Job-Object
进程树监控。Opi 不内置 Docker、VM、SSH 或远程执行 adapter；package 进程拥有与
`opi` 相同的 OS 权限，因此应将 package 视为受信任代码。`opi-sandbox` 只为目标
进程树提供纵深防御，不是完整的安全边界。

## 嵌入与协议

| Crate | 用途 |
| --- | --- |
| [`opi-telemetry`](crates/opi-telemetry) | 后端中立的 context、span、metrics 和 schema，以及可选 tracing 适配 |
| [`opi-ai`](crates/opi-ai) | Provider 无关模型 API、流式处理、用量、重试、凭据和模型注册表 |
| [`opi-agent`](crates/opi-agent) | 产品无关 Agent 主循环、工具、hook、队列、会话、压缩、SDK 和 extension |
| [`opi-tui`](crates/opi-tui) | Ratatui 组件、对话与 diff 渲染、选择器、主题和终端图片 |
| [`opi-coding-agent`](crates/opi-coding-agent) | `opi` CLI、内置工具、package/config/session 装配和 `CodingHarness` |
| [`opi-protocol`](crates/opi-protocol) | 版本化 `command-execution-jsonl-v1` 协议类型、schema、codec 和 fixture |
| [`opi-sandbox`](crates/opi-sandbox) | 独立命令限制 SDK/CLI 和协议后端 |
| [`opi-eval`](crates/opi-eval) | 未发布的开发校准工具，用于 Agent 中立的跨 Agent 评测 |

`opi-eval` 是未发布的 Independent Companion：作为 Agent 中立的 workspace 成员
用于 Agent 中立的跨 Agent 评测，不依赖任何 Opi crate，也没有任何 Opi 产品
链接、注册或激活它。它不在 `opi` 中注册 provider、tool、package、command、
extension、启动 hook 或默认捕获路径，普通 `opi` 运行时行为不因它的存在而
改变。它当前仅用于开发校准，排除在产品 CI 和发布门槛之外；修改该工具时
执行其本地专项测试。

面向机器的表面仍是不稳定 0.x 契约：

| 表面 | 版本 |
| --- | --- |
| NDJSON | `NDJSON_SCHEMA_VERSION = 3` |
| SDK / RPC | `SDK_SCHEMA_VERSION = 3` |

精确契约以 crate 文档和实际输出的 schema/version header 为准，不能从 workspace
包版本推断协议兼容性。

## 开发与贡献

Workspace 使用 Rust edition 2024，并要求 Rust 1.97 或更高版本。

```sh
cargo build -p opi-coding-agent
cargo run -p opi-coding-agent -- --help
cargo test --workspace --exclude opi-eval --all-targets
cargo fmt --check --all
cargo clippy --workspace --exclude opi-eval --all-targets -- -D warnings
```

这些是开发命令示例，不是每次改动都要重跑的清单。[CI/平台策略](docs/engineering/ci.zh.md)
说明 Linux 默认检查、可选 Windows/macOS smoke 和大迭代的完整三平台回归。

修改仓库前请阅读 [AGENTS.md](AGENTS.md)，按需查阅编码、验证、上下文对齐与 Git 安全规则。
[文档导航](docs/README.zh.md) 指向工程指导、领域术语、架构决策和任务级迭代简报。
Bug 报告与功能讨论请提交到
[GitHub Issues](https://github.com/OdradekAI/opi/issues)。

## 许可证

[MIT](LICENSE) © OdradekAI。
