# opi-coding-agent

[![Crates.io](https://img.shields.io/crates/v/opi-coding-agent.svg)](https://crates.io/crates/opi-coding-agent)
[![Docs.rs](https://docs.rs/opi-coding-agent/badge.svg)](https://docs.rs/opi-coding-agent)

> `opi` 二进制与可嵌入编程 harness。

[English](README.md) | [opi workspace](../../README.zh.md)

`opi-coding-agent` 产出 `opi` CLI 与可嵌入的 `CodingHarness`：交互式 ratatui TUI、单次
文本与 NDJSON 模式、RPC harness、八个内置工具，以及会话/配置/package 处理。

## 当前状态

当前 crate 版本是 `0.8.4`，继承自 workspace 包版本。

本 crate 把 `opi-ai`、`opi-agent`、`opi-protocol` 和 `opi-tui` 连接成终端编程
Agent。它提供：

- `opi` CLI 二进制；
- 交互式 ratatui TUI 模式；
- 单次文本模式和 `--json` NDJSON 模式；
- `--rpc` JSONL 命令/事件模式；
- 模型、会话、分支和会话树选择器；
- 通过 `--image` 和 `/image` 附加图片；
- 会话 list/resume/fork/delete 命令；
- 8 个内置工具；
- 为 `bash` 提供可插拔的 `command.execute` 路由、Capability Permission 与失败关闭的
  外部 adapter；
- 配置、上下文文件加载、会话持久化、压缩、重试、用量、费用摘要、package/资源发现、
  诊断、可选 trace、OS-keychain 凭据 store，以及交互式 OAuth 登录/登出。

workspace 包版本是 `0.8.4`。当前 checkout 也可能包含未发布变更；delta 见
[CHANGELOG.md](../../CHANGELOG.md)。

opi 加固既有表面，而非新增核心工作流：类型化文件系统工具失败、显式 read/bash 截断、
有界的 gitignore-aware 导航、对 provider adapter 可见的失败工具结果、已脱敏的
provider auth/config 诊断，以及当任一轮 usage 未知或定价未知时会话费用汇总会被省略。

本 crate 也可以通过 `CodingHarness` 作为库使用，但多数用户应先从 CLI 开始。

## 安装

```sh
cargo install opi-coding-agent
opi --version
```

预编译二进制附在 [GitHub Releases](https://github.com/OdradekAI/opi/releases)。

## 快速开始

```sh
export ANTHROPIC_API_KEY=sk-ant-...

# 交互式 TUI
opi

# 单次提示词，助手文本输出到 stdout
opi "找出这个仓库中的 TODO 注释。"

# NDJSON 事件流
opi --json "总结这个 workspace。"

# 指定 provider/model
opi -m openai:gpt-4o "解释 crates/opi-coding-agent/src/main.rs"

# 给第一条提示词附加图片
opi --image screenshot.png "审查这张截图。"

# 在非交互自动化中允许 write/edit/bash
opi --allow-mutating "更新 README。"
```

请将 CLI 选项放在提示词前。如果提示词以 `-` 开头，先写 `--`。

在交互式 TUI 内管理已存储 OAuth 凭据：

```text
/login anthropic
/login github-copilot
/login openai-codex
/login openrouter
/logout <provider>
```

## CLI 命令与参数

运行 `opi --help` 可查看当前精确表面。重要命令和参数：

| 命令 / 参数 | 作用 |
|-------------|------|
| `[PROMPT]...` | 非空位置参数会进入单次文本模式。 |
| `-m, --model <SPEC>` | 模型 spec，例如 `anthropic:claude-sonnet-4-5-20250514`。 |
| `-c, --config <FILE>` | 显式 TOML 配置文件；必须存在。 |
| `-s, --system <FILE>` | 把用户系统提示词文件追加到内置编程提示词。 |
| `--non-interactive` | 强制单次文本模式；仍然需要提示词文本。 |
| `--json` | 向 stdout 输出 NDJSON session/agent 事件。 |
| `--json-compact` | 紧凑 `--json`：文本和 thinking 增量省略累积内容。 |
| `--rpc` | 通过 stdin/stdout 启动双向 JSONL 命令/事件模式。 |
| `--allow-mutating` | 在交互模式之外允许 `write`、`edit` 和 `bash`。 |
| `--execution-strategy <fixed\|rules\|model>` | 选择 `command.execute` 路由策略。 |
| `--execution-backend <local\|ADAPTER_ID>` | 选择固定执行 backend，或覆盖配置中的 backend。 |
| `--trust` / `--no-trust` | 针对本次会话的一次性项目信任覆盖；二者互斥。 |
| `--tools <TOOLS>` | 逗号分隔的内置工具 allowlist。 |
| `--no-tools` | 禁用所有工具。 |
| `--no-builtin-tools` | 禁用内置工具；Reference Product 不注册 extension 工具贡献。 |
| `--image <PATH>` | 给初始提示词附加一张图片；可重复。 |
| `--list-models` | 列出已配置 Provider 暴露的模型并退出。 |
| `--offline` | 禁用自动联网刷新模型目录。 |
| `--refresh-models [--force]` | 刷新公开目录和已配置的 OpenRouter 账号目录。追加 `--force` 可跳过公开目录的四小时间隔。 |
| `--list-sessions` | 列出已保存会话并退出。 |
| `--resume <ID>` | 恢复已保存会话。 |
| `--fork <ID>` | fork 已保存会话为新会话。 |
| `--delete-session <ID>` | 删除已保存会话并退出。 |
| `--export-session <ID\|PATH>` | 把会话导出为 markdown 或 JSON 到本地文件。 |
| `--format <md\|json>` | `--export-session` 的输出格式。 |
| `--output <FILE>` | `--export-session` 的输出路径。 |
| `--full-tree` | 导出完整会话树，而非仅活跃分支。 |
| `--exclude-tool-output` | 从导出中省略工具输出。 |
| `--exclude-thinking` | 从导出中省略思考内容。 |
| `--redact <summary\|verbose\|none>` | `--export-session` 的脱敏模式。 |
| `--generate-completion <SHELL>` | 为 `bash`、`zsh`、`fish`、`powershell` 或 `elvish` 生成补全。 |
| `--trace <PATH>` | 为交互式、非交互文本、JSON 与 RPC 运行写入可选证据（`evidence.jsonl` + `manifest.json`）。 |
| `-v, --verbose` | 启用调试追踪。 |
| `doctor [--json] [--scope ...]` | 本地、无网络健康检查。 |
| `package <add|remove|list|doctor|enable|disable>` | 管理本地/git extension package 与可执行 package 的激活状态。 |

## Provider

`opi --refresh-models` 为已配置的 `anthropic`、`openai`、`github-copilot`
和 `openai-codex` 查询兼容 Pi 1.6.1 的公开目录。命令向 `pi.dev` 发送供应商 ID
和缓存验证器。目录查询只确认凭据是否已配置，过期登录令牌可留在钥匙串中，
等实际调用模型时再刷新。

用户配置目录中的 `remote-models.json` 以原子方式更新。终端和 RPC 会话从该缓存启动，
到期时在后台查公开目录。刷新最多运行 15 秒，并随前台模式结束。会话可选择刷新后发布的
聊天模型，实际请求使用本地配置的协议、端点和请求头。使用 `--offline` 或设置
`PI_OFFLINE` 会关闭自动联网查目录，包括 Radius 目录。`--list-models` 和单次提示
读取本地公开目录，提示仍可发往配置的模型端点。网络故障时继续使用最近可用的目录。
服务撤下某个供应商目录后，下次列模型或启动会使用内置模型。

OpenRouter 先检查公开分片，再向配置的 API 端点发送 `/models/user` 请求。
已有钥匙串密钥优先于 `OPENROUTER_API_KEY` 或 `api_key_env` 指定的环境变量。
在线终端和 RPC 启动时会在后台查询账号目录，终端登录成功后也会触发查询。
`--offline` 和 `PI_OFFLINE` 会跳过自动查询。每次刷新先不带缓存验证器查询公开分片，
再请求 `/models/user`。

同一密钥和端点可离线读取该账号的聊天模型、限制和价格。该密钥和端点首次刷新
成功前，opi 提供内置 OpenRouter 聊天目录。在 OpenRouter 会话中重开模型选择器即可
选到已发布的模型。更换密钥时，请重开已绑定上一账号的会话。若 `/models/user`
返回 401、403 或 404，opi 为该密钥和端点
保存公开目录。其他请求失败及取消会保留之前的快照。

| 前缀 | 后端 | 默认凭据/配置 |
|------|------|---------------|
| `anthropic:` | `AnthropicProvider` | `ANTHROPIC_API_KEY` |
| `openai:` | `OpenAiResponsesProvider` | `OPENAI_API_KEY` |
| `openai-responses:` | `OpenAiResponsesProvider` | `OPENAI_API_KEY` |
| `openrouter:` | OpenRouter Chat Completions 和 Messages | [迁入 Pi 密钥](#迁移-pi-openrouter-账号)、`/login openrouter` 或 `OPENROUTER_API_KEY` |
| `mistral:` | Mistral profile | `MISTRAL_API_KEY` |
| `google:` | 使用内置 Google 聊天目录的 Gemini | `GEMINI_API_KEY` |
| `amazon-bedrock:` | 以规范 ID 注册的 `BedrockProvider` | `AWS_BEARER_TOKEN_BEDROCK`、AWS 签名凭据或共享 AWS profile |
| `azure:` | `AzureCatalogProvider`，支持 Responses 和 Chat Completions | `AZURE_OPENAI_API_KEY`，以及配置的端点或 `AZURE_OPENAI_BASE_URL` / `AZURE_OPENAI_RESOURCE_NAME` |
| `google-vertex:` | 使用内置聊天目录的 Vertex AI | Express 使用 `GOOGLE_CLOUD_API_KEY`；ADC 或 `VERTEX_ACCESS_TOKEN` 需要配置 project 和 location |
| `github-copilot:` | opi 内置目录，映射到 Anthropic Messages、OpenAI Chat Completions 与 OpenAI Responses | 通过 `/login github-copilot` 写入 OS keychain |
| `openai-codex:` | opi 内置目录，使用专用 Codex Responses 路由 | [迁入 Pi 账号](#迁移-pi-openai-codex-账号)，或通过 `/login openai-codex` 写入 OS keychain |
| `radius:` | 通过 Pi Messages 使用网关目录 | [迁移的 Pi 账号](#迁移-pi-radius-配置)、`/login radius` 写入的 OS keychain 凭据或 `RADIUS_API_KEY` |
| 已配置 profile | OpenAI-compatible profile | profile 自己的 `api_key_env`、`base_url` 和模型列表 |

Provider 凭据环境变量名、base URL 和代理可以在配置中覆盖。

`openai:` 与 `openai-responses:` 共用内置 OpenAI 聊天目录，并发送
`POST /v1/responses`。两个入口各自读取对应的 provider 配置。`base_url`
可以填写服务原点或以 `/v1` 结尾的 API 基址。使用 `openai:chat-latest`
等带前缀的模型 ID 指定入口。

按目录 ID 选择 Azure 模型，例如 `azure:gpt-6.1-terra`。 若资源上的部署名
不同，可设置 `AZURE_OPENAI_DEPLOYMENT_NAME_MAP=gpt-6.1-terra=terra-prod`，
多个映射以逗号分隔。把 `[providers.azure].deployments` 改为此映射，并将
默认模型换成目录 ID。`[providers.azure].endpoint` 和 `api_version`
的优先级高于对应的环境变量。

Google 运行工厂和 `--list-models` 共用 23 条内置记录。可以选择
`google:gemini-pro-latest` 等目录 ID。通过代理发送请求时，在
`[providers.google].base_url` 填写代理原点或路径前缀。运行入口会追加
`/v1beta/models/{id}:streamGenerateContent?alt=sse`。

Vertex 运行工厂和 `--list-models` 共用 13 条内置记录。移除
`[providers.google-vertex].models`，在 `[defaults].model` 选择当前模型，例如
`google-vertex:gemini-3.1-pro-preview`。Express 使用 `GOOGLE_CLOUD_API_KEY` 和
publisher 集合。使用 ADC 或 `VERTEX_ACCESS_TOKEN` 进行 Bearer 认证时，在
`[providers.google-vertex]` 同时配置 `project` 和 `location`。两种模式都可通过
`base_url` 指定代理主机或路径前缀。CLI 会为 Bearer 请求追加项目和位置路径。

### Canonical provider id 与旧引用迁移（任务 20.34）

provider 前缀是 canonical 的（`google`、`google-vertex`、
`amazon-bedrock`）。旧引用仍可加载：`[providers.gemini]`、
`[providers.vertex]` 与 `[providers.bedrock]` 配置块、以及带旧前缀的
`defaults.model` spec 会在加载时内存迁移——canonical 块未配置时采
纳、两者都显式时记录冲突（canonical 胜出，旧块忽略）、整趟可重入。
不重写任何配置文件。凭据 store 的账户 key 同形：
`resolve_account_reference` 先探测 canonical key 并以仅元数据方式回
退旧 key，双键并存冲突在任何 copy 之前检出，`switch_provider_account`
是显式的、从不覆盖的切换。历史适配器 id（`gemini`、`vertex`、
`bedrock`）仍是适配器内部实现，从不注册为可派发别名。

### 自定义 mapped provider

`[providers.custom.<id>]` 定义一个 mapped provider，并让所有 route 共享一个凭据
source 与 auth scheme；provider `api` 和 `base_url` 是默认值，model 值优先。

```toml
[providers.custom.acme]
name = "Acme"
base_url = "https://api.acme.example"
api_key_env = "ACME_API_KEY"
auth_scheme = "bearer"
api = "openai-completions"

[[providers.custom.acme.models]]
id = "chat"
display_name = "Acme Chat"
context_window = 128000
max_output_tokens = 16384
thinking_level_map = { low = true, high = "high", max = false }
```

自定义 model 只能使用 `anthropic-messages`、`openai-completions` 或 `openai-responses`；thinking map 用 `true` 表示 identity、`false` 表示 unsupported，或用 string 表示 wire 值。
model `api` 与 `base_url` 覆盖 provider 默认值。model 还可
声明 capabilities、按 wire 加 tag 的 `compat`、base pricing 与严格递增的
`pricing.tiers`。兼容元数据按 wire 加 tag；只有 input token 严格大于
`input_tokens_above` 时才应用 pricing tier；Provider 管理的鉴权 header 保持保留。
subscription-only `openai-codex-responses` wire 不能由自定义 TOML 选择。

通过 coding agent 发出的请求可在 provider 和 model 下各设 `headers` 表。模型值覆盖
供应商值，调用选项可以在标头转换前覆盖值或用 `null` 移除。标头值
`tenant-${ACME_TENANT}` 会在每次调用时展开变量。值中可使用 `$NAME` 或 `${NAME}`。
用 `$$` 表示字面美元符号，用 `$!` 表示字面感叹号。开头的 `!` 按字面文本处理。

`api_key_env` 填写环境中的 API key 变量名。常规查找先尝试已保存的 key，再查该变量。嵌入应用可用
`Request::with_auth_env` 为一次调用提供环境值，覆盖凭据中的作用域值和环境值。
显式空值回退到环境查找。缺少标头引用的变量时，请求在发包前失败。重试沿用该调用
的凭据与展开值。`build_provider` 和 `build_provider_with_resolver` 返回的独立
适配器使用经过校验的 provider 标头原值。

映射的自定义路由支持用 `Request::with_auth_api_key` 为一次 Models 聊天调用提供 key，
也可用 `ChatAuthOptions::api_key` 查询同一选择逻辑。显式 key 跳过存储读取，所需标头变量
由本次调用的环境覆盖值和环境变量提供。显式空 key 使查询返回未配置，聊天调用在发包前失败。

自定义 `openai-responses` 模型默认生成会话亲和信息。可在模型的 `compat` 中将
`prompt_cache_key_mode` 设为 `auto`、`enabled` 或 `disabled`。`disabled` 省略自动缓存键。
设置 `send_session_id_header = false` 可同时省略该映射模型的自动缓存键和亲和标头。
[Responses 亲和格式](../opi-ai/docs/providers.zh.md)

只提供 `openai-responses` 模型的自定义 provider，可在 `headers` 表里配置显式
`session-id` 或 `x-client-request-id`。用小写名称直接覆盖自动标头值。
这些覆盖作用于 HTTP 字段，缓存键仍由会话 ID 生成。

只提供 `anthropic-messages` 模型的自定义 provider，可在 `headers` 表中配置
`anthropic-beta`，以逗号分隔功能名。SDK 的模型和调用选项可以替换或移除它。鉴权和传输字段
遵循 provider 的准入规则。

自定义 Anthropic Messages 模型的网关支持 thread 字段时，可以在模型的 `compat` 中
设置 `supports_message_threads = true`。设置 `false` 可关闭线程。
[Anthropic 消息线程](../opi-ai/docs/providers.zh.md#anthropic-消息线程)

### 迁移 Pi Radius 配置

运行 `opi --list-models` 或启动 opi 即可接入已保存的 `radius` 配置。
Opi 从用户级 `~/.pi/agent` 或 `PI_CODING_AGENT_DIR` 指定的绝对路径读取 Pi 文件，
继承 `models.json` 的网关和 `settings.json` 的 Radius 模型选择。
已有 opi 模型配置和命令行选项优先。

离线列表恢复 Pi 已保存的 Radius 目录，显式空目录也有效。Pi 未保存目录时，
opi 从旧 OAuth 条目恢复聊天模型并另存一份。以 Radius 为当前模型的长驻会话
在启动时刷新目录，刷新等待预算为五秒。单次提示可以直接使用缓存中的模型。
设置 `PI_OFFLINE=1` 可跳过启动刷新。显式发送提示仍需要连通所选模型。

可用的旧 OAuth 账号或字面 API key 会迁入可用的 OS keychain。Opi 首先读取
`auth.json`，该文件缺失时读取 `oauth.json` 或旧设置中的 API key。
钥匙串内同一网关的账号优先。凭据和请求端点绑定到该网关的源地址。
旧 Pi 文件保持原样，迁入完成后的 opi 会使用自己的配置和目录。
显式退出账号后，重开不会重新导入旧账号。

账号可用时，首次请求无需手动导入或重新登录。账号或刷新令牌被网关撤销时，
在同一网关使用 `/login radius` 重新登录。OAuth 的持久化需要可用且已解锁的钥匙串。
Pi 的自定义 Radius 供应商 ID 尚未纳入此迁移。开始在 opi 中轮换凭据后，
请在 opi 继续使用该账号，避免 Pi 重用旧刷新令牌。

### 迁移 Pi GitHub Copilot 账号

运行 `opi --list-models` 或启动 opi 会话即可接入 Pi 已保存的
`github-copilot` OAuth 账号。Opi 从用户级 `~/.pi/agent` 或
`PI_CODING_AGENT_DIR` 指定的绝对路径读取 `auth.json`。只有该文件缺失时，
才读取旧版的 `oauth.json`。

Opi 将账号及其聊天和分类清单存入系统钥匙串。访问令牌过期时也可离线列模型。
已有的 opi 账号优先。迁入账号后，在 opi 配置及命令行都未指定模型时，可以沿用
Pi 保存的 Copilot 模型，或从可用的 Copilot 模型中选择。

首次联网请求按需续期。GitHub 授权仍有效时无需再次登录。授权被撤销时，
使用 `/login github-copilot` 重新登录。Pi 源文件保持原样。在 opi 主动退出
后，重开仍保持退出状态。

如果在 Pi 中使用 `COPILOT_GITHUB_TOKEN`，启动 opi 时继续设置该变量即可。
仅配置 Copilot 时，opi 优先使用 Pi 保存且可选的 Copilot 模型，默认从
`github-copilot:gpt-6.1-sol` 启动。显式指定的 opi 模型或已有凭据的
内置 Anthropic 默认线路优先。令牌由进程环境提供，无需 OAuth 登录。
退出会移除已保存的账号，之后的请求仍可使用环境中的令牌。

### 迁移 Pi OpenAI Codex 账号

运行 `opi --list-models` 或启动 opi 会话，会把 Pi 保存的 `openai-codex`
OAuth 账号迁入系统钥匙串。源文件位于 `~/.pi/agent/auth.json` 或
`PI_CODING_AGENT_DIR` 指定的绝对目录。`auth.json` 缺失时读取旧版 `oauth.json`。
已有的 opi 账号优先。启动时未显式指定模型，且已保存的模型仍在本地目录中，
opi 会沿用该模型选择。

访问令牌剩余有效期不超过五分钟时，首次请求会先续期。授权有效时无需手动导入或重新登录。
授权失效或被撤销后，使用 `/login openai-codex` 重新登录。主动退出后，重新启动 opi
仍保持退出状态。Pi 源文件保持原样。在 opi 首次成功续期后，请在 opi 继续使用这个账号，
避免两端重复使用同一刷新令牌。

Codex 模型连接和令牌交换使用同一个 HTTP(S) 代理。继续使用进程的 `HTTPS_PROXY` 和
`NO_PROXY`，或保留 Pi 用户级 `settings.json` 的 `httpProxy`。未设置 HTTPS 代理变量时，
opi 优先读取该历史设置，再回退到 `HTTP_PROXY`。如果只在操作系统中配置了代理，
通过 `HTTPS_PROXY` 提供地址。代理透传 TLS 时，官方 Codex 端点可以使用默认信任根。
[SDK 代理和私有 CA 配置](../opi-ai/docs/transport.zh.md)

### 迁移 Pi OpenRouter 账号

启动 opi 或运行 `opi --list-models`，可将用户级 `auth.json` 中的 OpenRouter OAuth
凭据或字面 API key 迁入系统钥匙串。`auth.json` 缺失时，也读取旧 `oauth.json` 和
`settings.json` 的 API 密钥。源目录是 `~/.pi/agent`，也可用 `PI_CODING_AGENT_DIR`
指定绝对目录。已有 opi 凭据优先。未明确指定模型且 Pi 保存的选择在本地目录可用时，
opi 会沿用该模型。

有效密钥无需手动导入或重新登录。首次成功联网刷新会生成按密钥和端点隔离的账号目录。
Pi 按供应商保存的旧目录缺少该缓存所需的账号标识。密钥被撤销后可运行
`/login openrouter` 换钥匙。浏览器回调会等待交换结果。交换中取消会保留原有凭据，
登录保存后退出目录刷新则保留新密钥。`/logout openrouter` 会移除本地密钥，并阻止
旧 Pi 配置再次迁入。Pi 源文件保持原样。对于 Pi 命令或环境变量模板，请配置等效的
`api_key_env` 或重新登录。

## 凭据 Store 与 OAuth

`opi-ai` 拥有无 IO 的 `CredentialStore`、`OAuthProvider`、`LoginPresenter` 和
`AuthResolver` 契约。本 crate 拥有 `KeychainCredentialStore`、
`CredentialResolver`、环境变量查找、跨进程 `credential.lock` 与 Provider HTTP
refresh。持久化 API key 和 OAuth envelope 使用 OS keychain；backend 不可用时 API key
可回退到对应 env source。不会创建 opi 自行管理的明文凭据文件。`opi doctor` 和供应商
凭据状态检查使用无密钥探测，报告脱敏的已配置、缺失或后端不可用状态。
OpenAI Codex 列出本地目录时无需联网或刷新令牌。

opi 在打开凭据条目前为当前进程选择系统已有的后端。Windows 使用 Windows
Credential Manager，macOS 使用 macOS Keychain Services，Linux 使用 Freedesktop
Secret Service。异步凭据调用在阻塞工作线程上执行。即使调用方停止等待，工作线程
也会持有凭据锁，直到受保护的操作返回。

Windows 上保存的 OpenRouter 密钥等条目按 Windows 用户和供应商归属。
`APPDATA` 指定 opi 配置目录，`PI_CODING_AGENT_DIR` 指定 Pi 迁移来源。
同一个 Windows 用户下的不同配置共用 OpenRouter 凭据条目。

`github-copilot` 以内置目录为基线，按记录路由到
Anthropic Messages、OpenAI Chat Completions 与 OpenAI Responses。CLI 列表、终端
模型选择器和 RPC 切换离线读取合并后的公开目录，并按当前钥匙串 OAuth 凭据中的
聊天清单筛选。旧凭据省略聊天清单时，以及仅设置环境令牌时，显示完整目录。
账号清单为空时，选择器显示零条 Copilot 模型。保存的默认值和显式启动模型
仍可引用合并目录中的模型。每次请求优先使用当前 OAuth 凭据及账号端点。
钥匙串中没有凭据或后端无法读取存在标记时，非空白的 `COPILOT_GITHUB_TOKEN`
作为 Bearer 发往 `https://api.individual.githubcopilot.com`。OAuth 续期失败时，
当前请求结束。环境令牌被 API 拒绝时，更新变量后可再次请求。
`openai-codex` 以内置 Codex 目录为
基线，专用适配器将请求发送到 `/codex/responses`。新会话可选择已缓存的公开目录
中的聊天模型。

Copilot OAuth 在钥匙串中分别保存账号的聊天选择器与分类模型 ID。缺少分类清单的
旧 opi 凭据可见本地分类目录，刷新成功后会获得账号清单。

`/login openai-codex` 提供 Browser（默认）和 Device Code。Anthropic 与 Codex
Browser 是带 callback/manual-paste fallback 的 PKCE flow。GitHub Copilot 与 Codex
Device Code 调用 `present_device_code`，轮询 provider endpoint，绝不调用
`await_manual_code`。持久化凭据使用原生 OS keychain。开发期 id `copilot` 与 `codex`
没有 alias 或凭据迁移；这些开发期条目的用户必须使用规范 id 重新登录。没有已保存凭据时，
`ANTHROPIC_AUTH_TOKEN` 直接发送 Bearer 标头，优先于不可续期的订阅令牌
`ANTHROPIC_OAUTH_TOKEN` 和配置的 API key。Anthropic 离线列表和模型选择使用随附的
SDK 模型目录，并保留原有模型 ID。

在输出开始前收到 `CredentialNeeded` 后，只有同一 provider 的显式登录成功，outer TUI
才会对同一待处理轮次精确重试一次，且不追加重复 user message。
非交互、JSON 与 RPC 模式既不提示也不构造 presenter：它们报告规范 provider 与 `/login <provider>` 修复提示后失败。
`CredentialRevoked` 不可重试，绝不会造成自动重新登录。
`AccountIdMissing { provider_id }` 同样不可重试，但与撤销不同：已存储凭据缺少所选 wire
要求的 account identity。若在输出开始前发生，交互模式会保留待处理轮次，等待显式
`/login <provider>` 修复；文本模式以 `AuthFailure` 退出，JSON/RPC 发出带
`AccountIdMissing` 诊断的 `CredentialNeeded` 事件。

活跃 `session_id` 从 `CodingHarness` 经 Agent 主循环带入审查过的 Provider
cache-affinity 映射。其它新 `Request` 标量（`timeout`、`extra_headers`、
`CacheRetention`）仍是直接 `opi-ai` request 基底。`cache_write_1h_tokens` 与
`reasoning_tokens` 在会话费用摘要中保持子集记账。`refresh_models` 仍仅为基底、无生产触发；
CLI、TUI、RPC、doctor、模型列表和启动路径都不会调用它。

## 内置工具

工具位于 `src/tool/`。

| 工具 | 参数 | 说明 |
|------|------|------|
| `read` | `path`，可选 `offset`、`limit` | 1-based 行偏移；并行。 |
| `ls` | `path`，可选 `max_entries`、`max_depth` | 确定性目录列表；遵守 gitignore；并行。 |
| `glob` | `pattern` | 遵守 gitignore 的文件发现；并行。 |
| `find` | `pattern`，可选 `path` | 遵守 gitignore 的文件发现，可限制到子目录；并行。 |
| `grep` | `pattern` | 遵守 gitignore 的正则搜索；并行。 |
| `write` | `path`、`content` | 创建父目录；串行；修改性。 |
| `edit` | `path`、`old_string`、`new_string` | 替换唯一精确匹配，并记录 before/after details；串行；修改性。 |
| `bash` | `command`，可选 `timeout_secs` | 在 workspace 根目录运行；Windows 使用 `cmd /C`，Unix 使用 `sh -c`；串行；修改性。 |

`glob` 是 opi 的便利工具；pi-compatible workflow 不应依赖它作为唯一发现路径。

默认启用工具：

| 模式 | 工具 |
|------|------|
| 交互式 | `read`、`write`、`edit`、`bash` |
| 非交互 / RPC | `read`、`grep`、`find`、`ls`、`glob` |
| 非交互 / RPC 且显式允许修改 | `read`、`write`、`edit`、`bash` |

非交互/RPC 模式下，显式 allowlist 如果包含 `write`、`edit` 或 `bash`，必须同时设置
`--allow-mutating` 或 `defaults.allow_mutating_tools = true`。

## 工具结果契约

每个内置工具都返回同一运行时形状：

| 字段 | 含义 |
|---|---|
| `content` | LLM 可见的文本或图片输出。 |
| `details` | 面向 UI、JSON/RPC、会话和 trace 边界的结构化元数据。 |
| `is_error` | 操作失败或 `bash` 非零退出时设置。 |
| `terminate` | 预留给明确结束运行的工具。 |
| `truncated` | 输出因行数、字节或遍历上限被缩短时设置。 |
| `diagnostics` | 会提升为 opi diagnostics 和 traces 的结构化原因记录。 |

失败 details 在公共边界会被界定和脱敏。Provider 请求接收 LLM 可见内容和失败状态，
不会接收原始命令或路径敏感诊断上下文。

## 可信产品装配

产品策略保留在本 crate，而不进入 Agent Core。Reference Product 根据已解析的 run mode、
active tools、mutating opt-in、`command.execute` permission policy、complete-evidence 要求、
project trust、package activation 与 path scope 组装 `EffectiveUserPolicy`；Agent Core
只看到由此得到的不透明 policy reference 与 authorization decision。

产品还拥有通过 core 不透明类型传递的具体已校验 identity。
`evidence::{CLI_ASSEMBLY, SDK_ASSEMBLY, RPC_ASSEMBLY}` 是对应入口路径的固定
`AssemblyIdentity`，而 `tool_authority::{WORKSPACE_READ_CAPABILITY,
WORKSPACE_WRITE_CAPABILITY, COMMAND_EXECUTE_CAPABILITY}` 是内置
`CapabilityIdentity` 常量。Session identity 是动态值，不是全局常量：产品 manifest
装配通过 `SessionBinding::branch` 映射当前 branch tip，或发出
`SessionBinding::NoSession`。Agent Core 只校验和传递这些值；它不分配 Opi 产品名称或策略。

## 工具策略

八个内置工具分为只读和修改性两组。修改性工具仅在解析后的工具选择策略允许时运行。
对于 `bash`，`command.execute` 路由与 Capability Permission 是独立门：启用工具不会
授权外部 adapter，授权 adapter 也不会启用工具。这两个门都不是操作系统级 sandbox。

### 只读与修改性

| 工具 | 类别 |
|------|------|
| `read`、`grep`、`find`、`ls`、`glob` | 只读 |
| `write`、`edit`、`bash` | 修改性 |

`write` 与 `edit` 限制在工作区根目录；非交互式 `read` 同样受限，但交互式
`read` 可读取绝对路径与工作区外的路径。`bash` 不受路径限制。各模式默认启用
哪一组工具，以及非交互/RPC 模式下修改性工具对 `--allow-mutating` 的要求，见
上方[内置工具](#内置工具)。

### 参数优先级

工具参数按确定性优先级解析：

`--no-tools` > `--tools <list>` > `--no-builtin-tools` > 默认

`--no-tools` 禁用全部工具；`--tools` 仅保留指定的内置工具；
`--no-builtin-tools` 关闭内置工具。Extension 工具不会注册到 Reference Product，
因此该选择目前会让产品不再拥有已注册工具。否则使用模式默认值。

### bash 执行

| 方面 | 行为 |
|------|------|
| Shell | Windows 使用 `cmd /C`，Unix 使用 `sh -c`。 |
| 工作目录 | 工作区根目录。 |
| 执行 backend | 默认使用内置 `local`；`[execution]` 或 execution CLI 参数可以选择合格的外部 `command.execute` adapter。 |
| 超时 | 本地执行默认无超时。正数 `defaults.tool_timeout_ms` 可提供默认值，单次 `timeout_secs` 优先覆盖；外部 adapter 必须通过其中一项显式指定有限超时。 |
| 取消 | 取消令牌报告 `cancelled=true` / `timed_out=false`；超时报告 `timed_out=true` / `cancelled=false`。 |
| 有效执行契约 | 本地执行报告 `placement=host`、`guarantee=supervised`；外部 placement、guarantee、policy 与 limitations 来自 backend 的 `started` 事件。仅凭 adapter 身份不能证明安全保证。 |
| 路径限制 | `local` backend 不会把 `bash` 限制在工作区内；外部 backend 只受其报告的有效执行契约约束。 |
| 环境 | 继承自父进程，但绝不写入 details：`details.env = { "inheritance": "inherited", "values_included": false }`。只有当命令本身打印某个值时，该值才会暴露。 |
| 退出码 | 记录在 details 中；非零退出码置 `is_error`。进程在退出前被取消或超时时 `exit_code` 为 null。 |
| 输出 | 合并后的 stdout 与 stderr 上限 64 KiB。见[输出截断](#输出截断)。 |

### 输出截断

| 工具 | 上限 | 截断行为 |
|------|------|----------|
| `read` | 默认 2000 行 | 置 `truncated`，追加 `... N lines omitted` 标记，并记录 `details.truncated` / `omitted` / `line_count`。显式 `limit` 不受默认行数上限约束，但仍受 64 KiB 字节上限约束；`limit: 0` 不返回任何行并置 `truncated`。 |
| `bash` | 合并 stdout+stderr 64 KiB | 当总输出超过上限时，预览为合并后 stdout-then-stderr 的前 64 KiB，置 `truncated` 与 `details.truncated`，并尽力把完整合并输出落盘到临时文件，路径报告在 `details.full_output`。若无法创建该文件，则仅置 `truncated`。 |

### 导航边界

`grep`、`find`、`ls` 和 `glob` 使用同一个 gitignore-aware walker，包含 dotfile，
不跟随 symlink，并按确定性路径排序。`grep`、`find` 和 `glob` 每次最多返回 200 个
inline 结果；四个导航工具都会在访问 10,000 个条目后停止遍历。`grep` 还会跳过大于
1 MiB 的文件，并在累计读取 8 MiB 后停止。跳过文件和提前终止会尽量通过 `details`
和 diagnostics 报告。

### 非目标

以下各项刻意不在内置工具范围内（更广的产品边界见[边界](#边界)）：

- `command.execute` adapter 授权以外的通用权限系统
- 持久后台 bash 或 shell 会话
- 远程执行
- IDE 项目索引
- 语言服务器集成
- `write` / `edit` 时自动格式化
- package 生态扩展
- todo、plan mode 或 sub-agents 等工作流工具
- 内置原生限制；原生限制由 `opi-sandbox` 等独立 adapter 提供

修改性工具的可用性仍由工具选择校验。Capability Permission 与之独立，目前只适用于
`command.execute`。

## 命令执行与项目信任

默认的 Minimal Runtime 通过内置 `local` backend 执行 `bash`。
`[execution] strategy = "fixed"|"rules"|"model"` 配合
`backend = "local"|<adapter-id>`，可以改为选择已安装的外部 `command.execute` adapter。

- `--execution-strategy` 与 `--execution-backend` 只覆盖路由；它们绝不会授予 package
  信任或 Capability Permission。
- Installed、Trusted、Enabled、Selected 与 Permitted 是彼此独立的门。
  `opi package enable <NAME>` 在确认后授予 Package Trust 并启用 package。
  `[execution.permissions]` 归用户所有；项目配置不能授予权限。`local` 默认为
  `allow`，外部 adapter 默认为 `ask`。交互模式下，`ask` 提供单次调用授权或仅驻留
  内存的会话授权；无头模式以 `permission_required` 失败。
- 一旦选定外部 adapter，激活、协议、超时及其他执行失败都会失败关闭，不会回退到
  `local`。运行时结果会报告有效执行契约；仅凭 adapter 身份或 package 元数据不能证明
  限制保证。
- Opi 二进制不链接 `opi-sandbox`。已移除的 `[sandbox]`、`--sandbox` 与
  `--sandbox-require` 表面会被拒绝，且不提供别名。原生限制位于
  [`opi-sandbox`](../opi-sandbox) 等独立 package 中；它们可脱离 Opi 复用。
- 项目信任在启动期解析一次，先于任何项目资源或项目配置消费者（包括 `doctor` 与
  `--list-models`）运行。该 store 是位于 `{user_config_dir}/trust.json`（Windows 为
  `%APPDATA%\opi\trust.json`，Unix 为 `~/.config/opi/trust.json`）的扁平
  `Map<canonical_path, bool>`。当项目不受信任时，其 `.opi/config.toml`、
  `.opi/{skills,fragments,themes,extensions}`、项目级 `.opi/packages.toml` adapter 声明，
  以及项目 `AGENTS.md`/`CLAUDE.md` 都不会加载；这些上下文文件仍可通过 `read` 工具读取。
  信任门控的是资源*加载*，而非工具执行。CLI：`--trust` / `--no-trust`；
  `[defaults] default_project_trust = "ask"|"always"|"never"`（默认 `ask`，仅全局生效）。
  没有内置 `/trust` 命令，没有会话进行中的实时信任变更，也没有项目资源重新加载。

## 运行模式

交互式、单次运行和 RPC 退出时，先等待当前运行收尾，再等待释放该会话的模型资源。
保存的 JSONL 仍可用于续接。用相同 ID 重开时，Bedrock 和 Anthropic 从配置的
严格工具偏好开始。

### 交互式

没有提示词参数时，`opi` 启动 ratatui TUI。Slash 命令包括：

| 命令 | 作用 |
|------|------|
| `/model` | 打开当前 Provider 的模型选择器。 |
| `/session` | 打开会话选择器。 |
| `/session info` | 显示会话名称、标签、活跃分支、模型与思考元数据。 |
| `/name <name>` | 设置当前会话的类型化名称（`session_info` 条目）。 |
| `/label <label>` | 为当前会话添加标签（`label` 条目）。 |
| `/unlabel <label>` | 移除当前会话的某个标签。 |
| `/branch` | 打开分支选择器。 |
| `/tree` | 打开会话树选择器。 |
| `/fork` | 把当前活跃分支 fork 成新的父子会话。 |
| `/clone` | 把当前活跃分支 clone 成新的父子会话。 |
| `/image <path>` | 为下一条提示词排队一张图片。 |
| `/help` | 显示已注册的鉴权命令及其说明。 |
| `/login <provider>` | 运行获批 OAuth flow，并把凭据持久化到 OS keychain。 |
| `/logout <provider>` | 删除该 Provider 的已存储凭据。 |
| `exit` / `quit` | 退出。 |

通过 `/session`、`/fork` 或 `/clone` 成功替换会话后，TUI 先等待原会话的
`session_shutdown`，再释放其模型资源，然后接收下一条提示词。续接同一 ID
也会关闭原会话。`/branch` 和 `/tree` 在当前会话内导航，保留其资源。TUI
退出时会等待当前运行时的认证调用已经接纳的凭据写入完成或记录失败。替换后，
存储可在宿主仍运行时继续原会话已开始的写入。当前写入若排在原写入之后，
仍须等待同一存储锁释放。当前会话收尾后，交互式 CLI 恢复终端并退出。
进程退出可能中断原会话尚未完成的写入。强制终止可能中断当前写入，也可能使 CLI
无法收到其结果。外部 keychain 服务可在 CLI 退出后完成已接纳的写入。

### 非交互与 JSON

Provider 流失败时，stderr 在原有摘要后追加一行 JSON `DiagnosticPayload`，包含
`code`、`source`、`severity`、`message` 及安全的 `details.cause`，用来区分
传输失败、事件格式错误和缺失终止事件。采用 Summary 脱敏，原始上游错误内容仍被隐藏。
诊断中断响应时应同时保存 stderr 与 NDJSON；这不改变重试行为，也不代表部分响应已经完成。

文本模式把助手文本写到 stdout，把诊断写到 stderr。`--json` 会输出 schema header、
序列化 session/agent 事件，以及最终 `session_summary`，格式为 NDJSON。`session_header.schema_version` 为 `3`，生成工具调用时会逐步输出参数预览。
在 `session_summary` 中，`turns` 统计
已接受的用户提示词轮数，而 `provider_turns` 统计 provider 请求/响应周期（`TurnStart`
事件），因此使用工具的提示词通常 `provider_turns > turns`。
产品的 NDJSON 和 RPC 中，`MessageStart` 标记助手流开始。直接嵌入
`opi-agent` 的应用可以在进程内另外订阅输入、工具结果和中止相关的消息事件。
JSON 和 RPC 都交付完整工具调用和执行事件。
Token 合计包含每条完成的 assistant 响应，包括失败提示词产生的响应；以恢复的
已提交用量起算，并在 runner 生命周期内持续累计。失败提示词仍不会成为持久化
会话轮次。已知价格下的成本估算采用相同的已观察合计，用量或价格未知时成本仍
保持未知，不推算尚未完成响应的消耗。从会话重新启动时只恢复已提交的历史。
类型化 `CredentialNeeded` 失败以 code `3` 退出，点名 provider 与
`/login <provider>` 修复提示，绝不启动 OAuth flow 或阻塞等待输入。

文本和图片输入的 JSON 事件都会在 prompt 运行期间逐行写出并刷新。独立写入线程
最多处理一条尚未确认的行；慢速读取会让生产者等待，不引入整段轨迹缓冲、队列
溢出失败或累计输出上限。写入或刷新失败会取消 Agent 生命周期并以 code `1`
退出。Ctrl-C 的监听独立于输出等待，以 code `130` 退出，不会无限等待被阻塞的
系统写入。强制终止保留已写出的前缀，但可能打断一行，也无法补出缺失的终态事件
或最终摘要。嵌入者可通过 `run_json_to` / `run_json_with_content_to` 流式输出；
`run_json` / `run_json_with_content` 仍是显式内存捕获 API。同步事件回调期间的
取消需要独立驱动 token，例如 CLI 的多线程运行时；阻塞的写入线程会在系统写入
返回或进程退出时结束。

`--json-compact` 在序列化 `text_delta` 和 `thinking_delta` 前省略
`assistant_event.partial`。这些更新保留内容块位置和增量，清空 `event.message`
的累积内容，并省略被清空的 thinking 内容对应的签名。事件流仍可读取完整助手消息
和工具结果。默认 `--json` 写出产品事件投影中的完整快照。

#### 工具参数预览

两种模式都在 `MessageUpdate.assistant_event` 中输出 `tool_call_start`、
`tool_call_delta` 和 `tool_call_end`。JSON 模式以 `Agent` 行封装 `MessageUpdate`，
RPC 直接发送 `MessageUpdate`。两端工具更新采用同一紧凑格式，也可与
`--json-compact` 一起使用。

按每条助手消息内的 `content_index` 跟踪工具。开始事件提供 `id`、`tool_name`、
可选 `namespace` 和 `arguments` 字符串。每条增量保留当前预览的前 `keep_bytes`
个 UTF-8 字节，再追加 `delta`。偏移总在字符边界。预览无变化时也可能收到空
`delta`。参数沿用 Agent 订阅的脱敏规则，未完成的内容可能要等到有可公开预览才会显示。
`tool_call_end.tool_call` 给出完整的公开调用。用 `MessageEnd` 读取最终助手消息，
在该消息或本轮运行结束时清除未完成的预览。

退出码：

| Code | 含义 |
|------|------|
| `0` | 成功 |
| `1` | 运行时失败 |
| `2` | 配置错误 |
| `3` | 鉴权失败 |
| `4` | Provider 失败 |
| `5` | 工具失败 |
| `130` | 被中断 |

### RPC JSONL

`--rpc` 为 IDE、自定义 UI 和其他嵌入方启动持久双向 JSONL 协议。这是不稳定的 0.x
协议；客户端必须检查 `rpc_ready` header 中的 `schema_version`。当前 SDK/RPC
schema version 是 `3`。启动诊断会通过该 ready header 的 `startup_diagnostics`
字段暴露。

就绪行的 `event_version: 3` 标识与 `--json` 共用的工具参数预览格式。

命令包括 `prompt`、`continue`、`steer`、`follow_up`、`abort`、`set_model`、
`set_thinking_level`、`compact`、`session_info`、`extension_command`、`trace` 和
`quit`。

`quit` 的应答先于收尾。收到 `quit` 或输入 EOF 后，RPC 依次等待当前运行、
`session_shutdown`、模型资源释放和该运行时已经接纳的凭据写入。若关闭开始五秒后
运行仍未结束，RPC 请求强制中止并等待任务结束。扩展通知和资源释放使用该任务
最后采用的持久化会话 ID，包括预检期间创建的子会话。RPC 输出写入失败时也会
完成同一关闭流程，然后返回运行失败。

运行时状态拒绝响应可能包含 `error_code`：`unsupported_trace_request`、`agent_busy`、
`harness_unavailable`、`compaction_failed` 和 `extension_command_not_handled`。
`set_model` 和 `set_thinking_level` 的空闲态能力校验失败仍是自由文本错误，不带
`error_code`。

## 配置、会话与上下文文件

配置会合并用户配置、项目配置和显式 `--config` 文件。模型优先级依次为
`--model`、未传入 `--config` 时的 `OPI_MODEL`、显式配置、项目 `.opi/config.toml`、
用户配置和内置默认值。

Agent 默认没有固定轮数上限。在 `[defaults]` 中显式设置整数 `max_iterations`，
即可为每次提示词或续接运行设置产品层预算；省略时，由完成条件、停止 hook、错误和
取消决定终止。一轮包括一次逻辑 Provider 响应及其工具批次，Provider 重试不额外
消耗轮数。仍需下一轮却已耗尽预算时返回 `max turns exceeded`；在最后允许的一轮
自然完成仍算成功。零轮预算在任何 Provider 请求前失败。每次新运行重新计算预算，
它与输出 token、上下文大小和执行时限相互独立。

可在 TOML 中显式设置每次 Provider 请求的输出上限：

```toml
[defaults]
max_output_tokens = 16384
```

该可选值遵循配置层优先级，必须为正数、不超过所选模型的输出能力上限，并大于
已启用的 thinking budget。不兼容的组合会在发送 Provider 请求前失败。显式上限
会贯穿重试、工具续接及兼容的模型或 thinking 切换，关闭 thinking 后也保留。
不兼容的运行时切换会被拒绝，且不会持久化该变更。省略此项时，使用所选模型的
`max_output_tokens` 能力上限作为响应上限；模型切换及工具续跑后同样如此。
Thinking 与回答共享响应预算，启用 thinking 不会把响应上限缩成 thinking 预算
加一。启动时若 thinking 预算过大而必须缩小，会在模型上限允许的情况下为回答
保留 1024 token。

派发前，默认与显式响应上限都会按估算的剩余上下文收缩，预留 4096 token 安全余量，
必要时再次调整 thinking。该安全余量不是 4096 token 输出上限，也不是长程任务的
累计预算。

默认 thinking 等级为 medium，预算为 8192 token。启动时按所选模型支持的等级
调整默认值，优先选择更高的可用等级，其次选择更低等级；只提供 low/high/max 的
模型默认使用 high。在数字预算路径中，minimal 和 low 分别使用 1024 与 2048，
high、xhigh、max 至少使用 16384。显式 thinking 预算覆盖 medium 默认值，也可
提高这些较高等级的预算。使用 effort 的 Provider 则发送模型映射后的强度，max
不代表固定 token 数。显式启用模型不支持的 thinking 等级仍会在派发前被拒绝。

这是每次响应的上限，不是整个任务的累计预算。配对 benchmark 应为两端显式冻结
相同且受支持的输出、上下文及推理控制，并验证实际请求；不要依赖不同客户端的
默认值，也不要把合成 smoke 测试的小预算照搬到真实运行。

Hook 提议的下一轮状态也必须保留显式上限及兼容的模型／thinking 设置。不兼容的
提议会在状态应用前被拒绝，工具续接中的 Provider 请求之间同样执行该检查。

嵌入方调用 `CodingHarness::set_model` 会得到 `Result<(), String>`，需先处理
拒绝结果，再确认当前模型是否已切换。

自动压缩默认开启。在首个模型请求前及工具续轮之间，产品把当前上下文占用与所选模型
的 context window 减去 16384 token 比较。显式 `[compaction] threshold_tokens`
覆盖该阈值；`enabled = false` 关闭自动压缩。保留尾部按约 20000 token 选择，并保持
工具调用和结果成组完整；没有可删除的较早前缀时不执行压缩。

压缩通过当前模型生成较早前缀的结构化摘要，包含已有摘要，并继承准备后的 thinking
设置及配置的重试策略。摘要输出上限为预留量的 80%（13107 token），还受模型容量和
剩余上下文约束。摘要输入省略图片原始数据，单条工具结果限制为 2000 个 UTF-16 单元，
不会回退为截短原文。
摘要失败、为空、被截断或取消时不能替换会话。已完成消息、摘要 marker 和活动 Leaf
会在下一次请求前一起提交，同一个逻辑 run 和轮次预算继续使用。摘要 token 用量作为
独立 metadata 写入 marker，以便恢复时统计。`CodingHarness::compact` 和
`compact_with_diagnostic` 已改为异步，需要 await；手动压缩使用同一事务路径。
RPC 压缩在等待摘要时仍可通过 `abort` 取消。

用户配置路径：

- Windows: `%APPDATA%\opi\config.toml`
- Unix: `~/.config/opi/config.toml`

会话是 append-only JSONL 文件。默认位置是 Windows 的
`%LOCALAPPDATA%\opi\sessions\` 和 Unix 的 `~/.local/share/opi/sessions/`，可用
`OPI_SESSIONS_DIR` 覆盖。

Assistant 消息在 JSONL 中保留响应时的 `usage.cost` 快照：目录计价分量、总额和
`total_from_provider`，包括 provider 明确报告的零总额。恢复时原样保留这些字段。
缺少 `cost` 的旧消息仍可读取，使用默认费用分解，且不声称总额来自 provider。
会话费用摘要是另一项估算，按累计 token 用量和会话当前模型价格重新计算；摘要不入盘，
也不通过相加消息费用生成。因此价格变化可以改变摘要，而不改写历史消息。
用量或价格未知时，摘要仍不可用。

旧版会话中的模型记录可能是不带 provider 前缀的裸模型名。resume、fork 或
branch 时，只有当恰好一条可分发路由提供该模型时才会归一化；路由缺失或
有歧义时保持配置的模型并给出类型化的修复诊断，而不是猜测。加载和归一化
永不改写会话文件；旧的 serialize-only trace 文件与 `--trace` 写出的新
schema 证据并存时保持不透明且逐字节不变，新证据也从不覆盖或升级它们。

`CodingHarness` 会从 workspace 祖先目录向上到 git root 加载 `AGENTS.md` 和
`CLAUDE.md`，然后加载用户配置目录中的同名文件。空文件和超过 128 KiB 的文件会被
忽略。`OPI.md` 有意不加载。

## 资源与 Package

资源发现覆盖来自用户、项目、显式和 package 层的 extensions、packages、skills、
prompt fragments 和 themes。高优先级层覆盖低优先级层；同一层内的重复名称会作为
diagnostics 暴露。

Package 命令：

```sh
opi package add ./vendor/todo
opi package add --local ./vendor/todo
opi package add git:github.com/user/pkg@v1
opi package enable todo
opi package disable todo
opi package list
opi package list --json
opi package doctor
opi package doctor --json
opi package remove todo
```

Package 可以通过 `opi-extension-jsonl-v1` 协议启动 `process-jsonl` extension
adapter，或通过 `command-execution-jsonl-v1` 提供可执行的 `command.execute`
adapter。两者都是不稳定的 0.x 契约。安装可执行 package 不等于信任、启用、选择或
许可它；这些生命周期门彼此独立。Package 是以启动用户的操作系统权限运行的受信任代码，
package 权限声明只是元数据，不是强制执行的 sandbox 策略。

扩展 adapter 可以在 hook capabilities 中声明 `session_shutdown`。宿主发出
`hook`，其中 `reason` 为 `quit`、`resume` 或 `fork`，有持久化会话时附带
原会话的 `session_id` 和 `session_file`，替换时附带 `target_session_file`。
宿主收到 `hook_result` 后才释放模型资源。钩子失败会产生脱敏警告，关闭仍会继续。

## 作为库使用

`CodingHarness` 是嵌入入口。它可以直接构建，也可以通过 `CodingHarness::builder`
构建，并可配置自定义 hooks、会话恢复数据、工具选择、运行时 package 状态、资源
metadata 和启动诊断。

常用方法包括 `prompt`、`prompt_with_content`、`queue_images`、`subscribe`、
`cancel`、`cancel_token`、`set_model`、`model_picker_items`、`branch_picker_items`、
`resource_metadata`、`resolve_theme` 和 `session`。

用产品供应商配置构建 `CodingHarness` 后，可以调用
`available_classifiers(Some(provider))` 离线列出已有凭据的分类模型。内置线路覆盖
TypeSafe、OpenRouter、OpenCode Zen、Vercel AI Gateway、OpenAI Decisions 和
Cloudflare Workers AI。已配置的 Radius 网关在会话启动时恢复分类目录。
Copilot 从本地公开分片恢复已接入的分类记录，再按当前账号的分类清单筛选。
Copilot 的显式空清单会隐藏所有条目。
`classifier_model` 按供应商和模型 ID 查询已知记录，独立于可见性筛选。

`classify(provider, id, context, call)` 使用当前凭据运行已知分类模型。
返回值包含答案、用量和供应商错误。用 `ClassifierCall::cancel` 取消请求，用
`ClassifierCall::callbacks` 在结果返回前观察请求内容和每次响应头。分类调用
保留原有聊天历史。

用 `available_images(Some("openrouter"))` 按本地凭据发现图像模型。
`image_model("openrouter", id)` 查询已知图像模型，退出账号后仍可查询内置条目。
产品优先读取当前密钥和端点对应的图像目录缓存。OpenRouter 的账号聊天清单和
个性化聊天价格仅适用于聊天。

调用 `generate_images("openrouter", id, context, call)` 时，使用
`opi_ai::images::ImagesContext` 按顺序传入文本或参考图。按所选模型的 `input` 和
`input_limits` 选择参考图。等待结果可获得有序输出、
响应 ID、用量、已知费用及供应商错误。结果独立于聊天轮次。
用 `ImagesCall::cancel` 取消请求，用 `ImagesCall::callbacks` 观察载荷和已读取的
响应。产品入口沿用适配器的默认尝试次数。SDK 使用方可通过
`Models::generate_images_native` 指定重试选项。

最后一轮结束后，等待 `harness.close_session()`，或在 `NonInteractiveRunner`
上等待 `runner.close_session()`。方法会消费实例，等待扩展关闭、当前会话的模型
资源释放，并等待该运行时的认证调用已经接纳的凭据写入完成或记录失败。
关闭前可以多次调用 `run*`。

`CodingHarness::cancel` 以活跃操作为目标；`cancel_token(&mut self)` 则为下一次 run
generation 预先 arm，使 awaited preflight 期间观察到的取消继续绑定到该 run。
`NonInteractiveRunner` 以 `cancel_token(&mut self)` 暴露这种 armed 形式；调用 `run*`
之前先 clone token，因为 `run*` 会在整个生命周期完成前可变借用 runner。

## 边界

- `opi` 不收集 telemetry 或 analytics，也不会自动分享会话。
- `opi doctor` 默认不发起付费模型调用，也不做网络检查。
- 修改性工具策略不是操作系统级 sandbox。
- 核心 `opi` 没有原生限制 backend，也不链接 `opi-sandbox`。
- 生产级子 Agent、plan/todo、MCP，以及 `command.execute` 之外的通用 permission gate
  工作流是 examples/package 模式，不是内置核心工作流。
- 其余 OAuth 供应商和目录暂缓，大范围新增 first-class provider 列表也暂缓（兼容
  provider 保持为 config-driven 的 OpenAI-compatible profile）、
  已获批的 Anthropic 与 OpenAI Codex OAuth 登录流程之外的浏览器自动化、面向 package 的 provider 流式 adapter 协议、默认测试中的付费实时
  provider 调用，以及复制 pi 的 provider 专用配置文件格式。按 provider 的代理配置
  （`proxy.url` / `proxy.no_proxy`，环境变量 `HTTPS_PROXY` > `HTTP_PROXY` >
  `NO_PROXY`）和尽力而为的费用（显式未知值优先于虚假置信）已实现。详见 `opi-ai`
  README 的按 family 行为矩阵、OpenAI-compatible profile 标志（`system_role_override`、
  `max_tokens_field`、`tool_result_name_field`、`usage_in_stream`、
  `strict_tool_schema`、`reasoning_effort`、`cache_key`、
  `send_session_affinity_headers`、
  `require_assistant_after_tool_result`、`chat_completions_path`；外加用于静态请求 header 的按 profile
  `extra_headers`，它是 profile 配置字段，不是 `CompatConfig` 标志）、OpenAI Responses
  原生语义（`store` / `strict_tools` 已实现；静态 `reasoning_effort` 仅为遗留兼容性/profile
  元数据；`request.thinking` 与所选 `ModelInfo::thinking_level_map` 控制 Chat/Responses
  wire 输出；`previous_response_id` 推迟），以及缓存 / response-ID / 会话亲和行为。具体来说，
  `usage_in_stream` 会请求 `stream_options.include_usage`，OpenAI Chat 会从任何携带 `id` 的 chunk
  捕获 response ID，`require_assistant_after_tool_result` 在共享适配器中保持为纯元数据，而当任一轮
  usage 未知或定价未知时，会话费用汇总会被省略。

## 许可证

MIT。详见 workspace [LICENSE](../../LICENSE)。
