# 接入供应商

[English](provider-auth.md) · [SDK 快速开始](../README.zh.md#快速开始)

## 选择供应商和凭据来源

用 `Models::provider_ids()` 查看已注册的供应商 ID，用
`get_models(Some(id))` 查看该供应商的聊天模型。
`opi_ai::providers::builtin_profile(id)` 可以查询内置供应商的默认端点、
常用的 `api_key_env` 环境变量和 OAuth 支持情况。使用表中定义的供应商 ID，
例如 `google-vertex` 或 `amazon-bedrock`。

| 供应商 | 凭据与端点配置 |
| --- | --- |
| `anthropic` | SDK 依次读取 `ANTHROPIC_AUTH_TOKEN`（Bearer）、`ANTHROPIC_OAUTH_TOKEN`（API key）和 `ANTHROPIC_API_KEY`。使用工作负载身份联合时，设置 `ANTHROPIC_FEDERATION_RULE_ID`、`ANTHROPIC_ORGANIZATION_ID` 和 `ANTHROPIC_IDENTITY_TOKEN_FILE`。 |
| `openai` | 设置 `OPENAI_API_KEY`，或用已保存的 ChatGPT OAuth 凭据访问 Responses 聊天。Decisions 分类需要 API key。 |
| `openai-codex` | 通过 `Models::login` 使用旧版 Codex OAuth 流程。 |
| `github-copilot` | 使用 `Models::login` 或设置 `COPILOT_GITHUB_TOKEN`。OAuth 凭据提供账号端点，并分别记录聊天和分类模型列表。内置分类模型使用该端点下的 `/v1/decisions` 和 `/v1/systemone`。 |
| `azure` | 设置 `AZURE_OPENAI_API_KEY`，再设置 `AZURE_OPENAI_BASE_URL` 或 `AZURE_OPENAI_RESOURCE_NAME`。模型与部署名称不同时，用 `AZURE_OPENAI_DEPLOYMENT_NAME_MAP` 设置逗号分隔的 `model-id=deployment`。也可设置 `AZURE_OPENAI_API_VERSION`。 |
| `amazon-bedrock` | 使用 AWS profile、标准 AWS 凭据链或 `AWS_BEARER_TOKEN_BEDROCK`。默认使用所选模型的目录区域，可通过 AWS 配置或 `AWS_REGION` 指定区域。请选择该区域可用的模型 ID 或推理配置。 |
| `google-vertex` | Vertex AI Express 使用 `GOOGLE_CLOUD_API_KEY`。使用 Application Default Credentials 时，设置 `GOOGLE_CLOUD_PROJECT`（或 `GCLOUD_PROJECT`）和 `GOOGLE_CLOUD_LOCATION`。 |
| `cloudflare-workers-ai` 与 `cloudflare-ai-gateway` | 设置 `CLOUDFLARE_API_KEY` 和 `CLOUDFLARE_ACCOUNT_ID`。使用 Gateway 时还需设置 `CLOUDFLARE_GATEWAY_ID`。 |
| `qwen-token-plan` 与 `qwen-token-plan-cn` | 按地区设置 `QWEN_TOKEN_PLAN_TEAM_API_KEY` 或 `QWEN_TOKEN_PLAN_TEAM_CN_API_KEY`。SDK 也接受对应的旧变量 `QWEN_TOKEN_PLAN_API_KEY` 或 `QWEN_TOKEN_PLAN_CN_API_KEY`。 |
| `qwen-token-plan-individual` 与 `qwen-token-plan-individual-cn` | 按地区设置 `QWEN_TOKEN_PLAN_INDIVIDUAL_API_KEY` 或 `QWEN_TOKEN_PLAN_INDIVIDUAL_CN_API_KEY`。缺少专用密钥时，SDK 使用团队版同地区的旧变量。 |
| `radius` | 设置 `RADIUS_API_KEY` 或调用 `Models::login`。刷新方式见 [Radius 网关目录](#radius-网关目录)。 |

`register_builtin` 使用应用传入的 `AuthContext` 和 `HttpClient`。
`AmbientAuthContext` 在调用时读取进程环境。注入自定义实现时，在注册前用
`Models::set_auth_context` 设置同一个 Context。要修改端点，可按供应商 ID
配置 `BuiltinOverrides::base_urls`，或使用 `BuiltinOverrides` 上的 Azure、
Vertex 和 AWS 专用字段。要添加新供应商 ID 或本地模型，可[接入兼容端点](providers.zh.md#接入兼容端点)。

多协议供应商使用所选模型的 API 和基址。OpenRouter 的 Anthropic Messages 使用
`/api`，OpenAI Completions 使用 `/api/v1`。内置 Messages 路线在 HTTP 查询中
附加 `beta=true`。

Cloudflare 聊天线路用解析后的凭据作用域展开所选模型基址路径中的
`{CLOUDFLARE_ACCOUNT_ID}` 和 `{CLOUDFLARE_GATEWAY_ID}`。自定义路径可重复使用
这些占位符。Workers AI REST 发送 `Authorization: Bearer …`，AI Gateway 发送
`cf-aig-authorization: Bearer …`。

Azure 资源根路径、`/openai` 和 `/openai/v1/responses` 会解析为 `/openai/v1`。
如果配置的端点已经使用 `/openai/v1`，SDK 会保留其查询参数和端口。Responses
在解析后的基址上追加 `/responses`。如果自定义网关的请求路径为
`/gateway/responses`，请把基址路径设为 `/gateway`。所选 API 版本覆盖 URL
中的 `api-version`。

Azure Responses 从 `Request::session_id` 生成 `prompt_cache_key`，最多取前
64 个 Unicode 码点。模型的 `promptCacheKeyMode` 为 `disabled` 或请求使用
`CacheRetention::Disabled` 时，省略生成的缓存键。采样参数中显式指定的
`prompt_cache_key` 可以覆盖生成值。Azure 不自动发送亲和标头或缓存保留字段。

Bedrock 响应失败时，助手部分消息可包含 `bedrock_response_failure` 诊断。
当 `reason` 为 `request_id` 时，`detail` 是来自服务响应头的请求 ID，且受长度限制。

### Anthropic 订阅与工作负载身份

Anthropic 订阅凭据使用 Pi 1.6.1 的 Claude Code 标识（`claude-cli/2.1.322` 和
`x-app: cli`）。`ANTHROPIC_AUTH_TOKEN` 提供普通 Bearer 凭据。API key 和该 Bearer
凭据的优先级高于环境配置的工作负载身份。

工作负载身份联合向所选 Anthropic 基址下的 `/v1/oauth/token` 提交 JWT bearer grant，
端点须使用 HTTPS 或 HTTP 回环。设置 `ANTHROPIC_SERVICE_ACCOUNT_ID` 和
`ANTHROPIC_WORKSPACE_ID` 可在交换中附带相应 ID。适配器按有效期复用访问令牌。
交换失败时，调用以脱敏鉴权错误结束，并在可用时保留服务请求 ID。生成请求收到 401 时，
缓存令牌失效，下一次调用重新交换。

### AWS profile 与元数据凭据

内置 Auto 链将调用提供的候选 key 用作 Bedrock bearer token。显式空 key 跳过存储，
继续走原生凭据链。选中存储时，单次调用环境覆盖凭据作用域的同名值。
显式 `BuiltinAwsConfig::selection` 决定来源。原生链解析作用域值时，
`BuiltinAwsConfig::scoped` 中已配置的字段优先于环境值。不完整的 SigV4 凭据对在
该作用域来源内报错。

Bedrock 原生凭据链从 `AuthContext` 提供的主目录下的 `~/.aws/sso/cache`
查找 IAM Identity Center 令牌。先在 SDK 外执行 AWS SSO 登录以填充缓存。
命名 `sso_session` 的 profile 用该会话名作缓存键，内联 profile 用保留大小写的登录起始 URL。

使用 `AWS_EC2_METADATA_SERVICE_ENDPOINT`，或在共享 AWS profile 中设置
`ec2_metadata_service_endpoint`，环境变量优先。元数据供应方通过 `AWS_PROFILE`
选择 profile，默认使用 `default`。未指定端点时，模式为 `IPv4` 或 `IPv6`。
旧的 `AWS_METADATA_SERVICE_ENDPOINT` 请迁移为 `AWS_EC2_METADATA_SERVICE_ENDPOINT`。
`AWS_EC2_METADATA_V1_DISABLED=true` 会阻止回退到 IMDSv1。

内置 Bedrock 按模型端点选择代理，STS、SSO 和 SSO OIDC 使用同一代理选择。
ECS 和 IMDS 直连。凭据客户端独立校验 TLS 并拒绝重定向。宿主可用
`AWS_ENDPOINT_URL_STS`、`AWS_ENDPOINT_URL_SSO` 和 `AWS_ENDPOINT_URL_SSO_OIDC`
覆盖各自的服务端点，地址须使用 HTTPS 或 HTTP 回环。
[代理与 TLS 配置](transport.zh.md#配置代理或自定义-ca)

若 AWS 凭据交换需要信任私有 CA，用
`ReqwestSourceTransport::with_extra_roots_pem(pem, service_proxy)` 构建传输，
再传给 `BuiltinAwsConfig::transport`。可选代理显式用于这些服务请求，
ECS 和 IMDS 仍直连。模型请求的根证书与客户端身份在模型客户端上独立配置。

内置 Bedrock 从所选 AWS profile 获取两项模型重试设置。依次选择显式 profile、
凭据作用域的 `AWS_PROFILE`、宿主的
`AWS_PROFILE` 或 `default`。注册时的 `AuthContext` 通过 `AWS_CONFIG_FILE`
与 `AWS_SHARED_CREDENTIALS_FILE` 提供共享文件路径，默认路径位于 `~/.aws`。
同一 profile 下，`config` 中非空的 `max_attempts` 或 `retry_mode` 优先于
`credentials` 的同名项。可解析的宿主 `AWS_MAX_ATTEMPTS`、以及只要存在的宿主
`AWS_RETRY_MODE`，分别覆盖对应的 profile 配置。缺项时默认为三次和 `standard`。
命名 profile 使用自身的配置。
[重试策略与 TLS 失败](transport.zh.md#配置代理或自定义-ca)

### Vertex Application Default Credentials

内置 resolver 可用单次调用的候选 key 选择 Vertex Express，也可从本次调用取得
ADC 文件、项目和位置。显式 key 跳过存储。没有显式 key 时，依次选用已保存凭据的
key 字段、调用级 `GOOGLE_CLOUD_API_KEY` 和宿主 key。空 key 或 ADC 占位值选择 ADC。
普通流式入口会在发送模型请求前拒绝仅供 Live API 使用的 `auth_tokens/` 密钥。

ADC 依次从调用级配置、选中的已保存凭据和宿主读取
`GOOGLE_APPLICATION_CREDENTIALS`。没有显式文件时，从 `CLOUDSDK_CONFIG` 读取
`application_default_credentials.json`。宿主默认目录在 Windows 为
`%APPDATA%\gcloud`，其他平台为 `$HOME/.config/gcloud`。选中文件出错时，
调用会报告错误。`check_auth` 检查配置，全程无需交换令牌。

为 SDK 内置线路设置自定义模型端点时，使用 `BuiltinOverrides::vertex_auth.base_url`
或 `base_urls["google-vertex"]`。Vertex 专用字段优先。Express 和 ADC 都把这个地址
当作集合基址。如果路径没有 API 版本段，线路先补 `/v1`，再追加
`/publishers/google/models/{id}:streamGenerateContent`。如果网关要求 ADC 项目和位置
出现在 URL 中，请将 `/v1/projects/{project}/locations/{location}` 写入基址。
没有自定义集合时，宿主的 `GOOGLE_VERTEX_BASE_URL` 是端点前缀，SDK 追加
`/v1` 和 ADC 项目及位置。两项均省略时，Express 与 ADC `global` 使用
`aiplatform.googleapis.com`，ADC `us`、`eu` 使用
`aiplatform.{location}.rep.googleapis.com`，其他区域使用
`{location}-aiplatform.googleapis.com`。

完整模型 ID 直接提供 API 版本段后的资源路径，例如
`projects/project/locations/global/publishers/google/models/gemini-2.5-flash`。
Express 使用配置的主机和 key，ADC 使用配置的主机和凭据作用域。
自定义网关的前缀写入基址，模型所属项目和位置写入模型 ID。

内置默认 ADC owner 为每次新的逻辑调用获取访问令牌，之后调用模型 payload 回调。
注入 `BuiltinVertexConfig::adc` 时，沿用该 owner 的复用策略。取消会终止普通交换。
已经启动且可能轮换凭据的刷新可在取消调用返回后完成，并将替换凭据提交到内存。
默认凭据客户端独立读取
宿主的代理环境变量。HTTP 和 HTTPS 凭据请求经过代理时均使用 CONNECT。
令牌请求接受最多 20 跳同源重定向。协议、主机或端口改变时，
在向目标发送凭据前终止交换。凭据来源的 GET 跨源时移除 `Authorization` 等受保护头。
本地元数据直连，包括链路本地的 ADC URL 来源。证书型 ADC 使用专属 TLS 配置，
且只在 STS 交换时出示客户端证书。
[代理与 TLS 配置](transport.zh.md#配置代理或自定义-ca)

若普通 ADC 交换需要信任私有 CA，用 `ReqwestAdcTransport::with_extra_roots_pem(pem, proxy)`
构建 `AdcNativeOwner` 的传输，再将 owner 传给 `BuiltinVertexConfig::adc`。
该传输使用显式代理参数和独立的根证书。配置在模型客户端上的 CA 不会授予 ADC 信任。

## 检查、保存和解析凭据

`Models::new` 默认使用内存 `CredentialStore`。对支持 API key 或 OAuth 的内置
供应商，已保存的凭据优先于环境凭据。`ApiKeyCredential` 也可通过该供应商的
`AuthContext` 提供作用域内的配置值。

- 用 `check_auth(id).await` 检查配置而不刷新凭据。`Ok(None)` 表示缺少供应商
  或配置。来源访问失败会返回错误。过期的 OAuth 凭据仍可能被判定为已配置。
- 用 `get_available(Some(id)).await` 筛选聊天模型，或用
  `get_available_of_type` 筛选某一类操作。筛选会考虑已保存的账号限制。
  对聊天操作，空的模型 ID 列表会隐藏该账号的全部聊天模型。最终访问权限由远端服务决定。
- 用 `get_auth(id, overrides).await` 解析凭据。未配置时返回 `Ok(None)`，
  OAuth resolver 可能会刷新令牌。
  要显式传入凭据，在 `AuthResolutionOverrides::api_key`、`bearer`、
  `aws_sigv4` 中选一个。已注册类型化聊天 adapter 时，可把返回的 `ResolvedAuth`
  传给 `Models::stream_direct` 或 `complete_direct`。应用自定义请求头使用 `extra_headers`。
- 用 `get_chat_auth(id, model, &env, &cancel).await` 查询聊天凭据和可编辑标头。
  传 `None` 只查询供应商设置，传 `Some(record.info())` 可合并模型标头。
  `auth::AuthEnv` 为支持作用域环境的凭据来源提供单次调用值。发送聊天请求时，
  `Request::with_auth_env` 把这些值交给同一个 resolver。查询支持取消，发出零条
  聊天请求，也不执行请求转换。将查询返回的值视作敏感信息。
  Bedrock 和 Vertex 会解析可用于请求的原生凭据，可能访问凭据服务。
  用 `check_auth` 检查注册来源的配置状态。
- 用 `get_chat_auth_with_options(id, model, options, &cancel).await` 和
  `ChatAuthOptions` 把候选 key 交给支持它的 API key 方法。该方法可要求
  `CLOUDFLARE_ACCOUNT_ID` 等作用域字段。有对应方法时，显式 key 跳过存储读取。
  仅支持 OAuth 的路由使用已保存的凭据。内置 key 与 OAuth 方法先检查存量凭据类型。
  Bedrock 和 Vertex 原生 resolver 对存量 OAuth token 报告鉴权错误。
- 用 `Request::with_auth_api_key` 为一次 Models 聊天调用提供候选 key。选中的 resolver
  决定是否采用该 key，并可解析所需的作用域字段。重试沿用已准备的凭据。鉴权标头和端点
  由供应商管理。直接调用使用注入的 `ResolvedAuth`。
- 存储中的 OAuth token 有效期足够时，查询读一次就能返回。刷新门槛取五分钟与
  `ChatAuthOptions::min_oauth_validity` 的较大者，再加上流程的 `refresh_margin()`。
  GitHub Copilot 额外预留五分钟，存储中保留服务端实际到期时间。普通请求在距实际
  到期十分钟以内触发刷新。
  剩余时间达到或低于该门槛时，查询在序列化的存储更新中刷新。显式最低有效期及其余量也适用于
  刷新确认后的 token。新凭据已保存后，有效期过短仍会使查询失败。取消结束查询的等待，
  已启动的刷新可以继续完成。
  自定义 resolver 可通过 `AuthResolver::resolve_chat_lookup` 支持这些选项。
- 用 `set_credential_store` 接入共享或持久化存储。`Models::login(id, presenter)`
  通过你提供的 `LoginPresenter` 完成登录交互，等待写入确认后返回。
  使用已配置的内置流程时，若 presenter 已取消，登录会在首次提问或绑定回调前返回。
  `logout(store, id)` 从传入的 store 删除本地凭据。如需撤销远端凭据，请通过供应商处理。

放弃等待已提交的写入时，写入仍可能继续。需要确认写入结束时，等待 mutation 的
返回结果，或使用存储的 `mutation_barrier`。

### Codex OAuth 传输

内置 `openai-codex` 使用传给 `register_builtin` 的 `HttpClient` 所选代理和 TLS 信任来源。
令牌交换和续期使用 HTTP/1.1，关闭重定向，并省略模型连接的 mTLS 客户端身份。
自定义注册可以用 `CodexOAuthProvider::with_model_transport` 获取同样的配置，
或用 `with_http_client` 提供独立的凭据客户端。Coding Agent 首次使用时会迁入
Pi 已保存的 OAuth 账号。[产品迁移](../../opi-coding-agent/README.zh.md#迁移-pi-openai-codex-账号)

### Copilot 账号目录

三条 Copilot 聊天协议均以 Bearer 发送令牌。内置线路收到 HTTP 401/403 时，
已保存的 OAuth 授权返回类型化的 `CredentialRevoked`，静态令牌返回 `AuthFailed`。
两种结果均结束本次请求，宿主可继续通过账号入口管理凭据。

Copilot 登录和令牌刷新会读取账号的 `/models`。SDK 分别记录聊天选择器与分类模型
ID。分类清单收录策略未禁用的 `decisions` 条目，明确禁用工具调用的条目会先被排除。
刷新成功时，新令牌和两份清单一起保存。刷新失败时保留原凭据。

`get_available_classifiers(Some("github-copilot"))` 和
`get_available_of_type(CatalogOperation::Classifier, ...)` 取账号清单与已注册
分类记录的交集。旧凭据缺少清单或使用 API key 时，可见全部已注册分类模型。
显式空列表表示没有可用分类模型。这些查询无需刷新凭据。聚合查询
`get_all_available` 对每个内置供应商使用同一份凭据快照处理各类操作。
仍可按 ID 直接查找分类模型，明确发起的请求由远端服务授权。

直接构造 `OAuthCredential` 或 `Credential::OAuthToken` 的 Rust 宿主，可为缺少
分类清单的凭据设置 `available_classifier_model_ids: None`。

## 独立 OAuth 命令

在 opi 源码仓库中启用 `oauth-store`，可安装独立的开发命令。

```sh
cargo install --path crates/opi-ai --bin opi-ai --locked --no-default-features --features oauth-store
opi-ai list
opi-ai login
opi-ai login anthropic
opi-ai login anthropic --browser
opi-ai login openai-codex --no-browser
```

`list` 列出支持 OAuth 的内置供应商。`login` 接受供应商 ID，省略时会提示选择。
帮助、供应商列表和登录提示写到 stdout。无效命令、无效选择及登录失败写到 stderr，
退出状态为 1。在回答供应商或登录方式选择前关闭输入，退出状态为 0。

`login` 默认显示登录方式菜单和登录地址。传入 `--browser` 后，命令在供应商支持时
选择浏览器方式，并用系统启动器打开登录或设备验证地址。启动失败时仍可手动打开显示
的地址。传入 `--no-browser` 后，命令选择供应商提供的备用方式并显示地址。使用任一
显式模式时，Ctrl+C 以状态 1 退出，且保留先前保存的凭据。需要私有 CA 时，为当前
`opi-ai` 进程设置 `NODE_EXTRA_CA_CERTS`，指向 PEM 证书包。此设置为该进程的 OAuth
HTTP 客户端追加信任根。

登录成功后，命令将 Pi 格式的 OAuth 记录写入当前目录的 `auth.json`。它保留其他供应商
的记录，文件替换成功后才报告完成。命令保留无法解析的文件，便于恢复，并通过
`.auth.json.lock` 协调多个 `opi-ai` 进程的写入。文件包含访问和刷新令牌。支持 Unix
权限的文件系统以 `0600` 创建文件。在 Windows 和使用 Windows 访问控制的挂载点，
请放在仅自己账号有访问权限的目录中。
Copilot 账号的分类清单已知时，登录文件写入 `availableClassifierModelIds`，
其中空清单也会写入。
Radius 将获准的权限保存在 `scope`，各项之间以空格分隔。

SDK 与编码代理各有自己的凭据存储。在代码中管理 SDK 登录时，用 `Models::login` 接入
你的存储。由宿主管理登录和存储时，也可用 `auth::oauth::builtin_oauth_provider`
构造单个内置流程，无需加载模型目录。OpenAI 直连登录需要向
`OpenAiChatGptOAuthProvider::production` 提供安装 ID。

共享 OAuth 回调以 UTF-8 HTML 返回结果，并通过 `Cache-Control: no-store` 禁用缓存。
宿主可使用 `auth::oauth::page` 生成确认或失败页面。渲染器把消息和可选详情转义为
文本。Opi 的回调页使用本地状态文案，供应商诊断由登录结果承载。

OpenRouter 的 PKCE 回调先解码授权码，再发送密钥交换请求。浏览器等待交换完成，
收到成功或脱敏的失败结果。交换期间取消会关闭尚未结束的回调，且不返回新凭据。
OpenRouter 返回的访问值是永久 API key。

Kimi OAuth 优先读 `KIMI_CODE_OAUTH_HOST`，为空或未设置时读取 `KIMI_OAUTH_HOST`。
自定义地址使用 HTTPS 或回环 HTTP。

## 离线内置 Model Catalog

启用 `catalog-bundled` 后，调用 `Catalog::builtin()` 可直接读取包内目录。
`Catalog::model` 接受供应商 ID、操作和模型 ID，因为聊天和图像目录可能包含
同名模型。要查看当前 `Models` 已注册和已恢复的目录，调用 `Models::get_models_of_type`。
查询 `providers::builtin_profile` 也无需启用传输 feature。

`Catalog::from_bytes` 校验 opi 目录归档，归档格式版本为 2，模型数据格式版本为 1。
用 `catalog.provenance().revision` 标识校验后的内容。
[opi 仓库中的目录维护说明](../resources/catalog/README.zh.md)

## 刷新动态目录

用 `ModelsStore::open(cache_path)?` 打开缓存，并用 `models.set_models_store(store)`
接入。应用显式调用 `Models::refresh` 更新目录。`allow_network: false` 只恢复缓存，
无需解析凭据。默认允许为所有已注册供应商访问网络。用 `RefreshReport::status()`
查询本轮状态，用 `entries()` 查看各供应商是否失败。刷新失败会保留最近可用的目录，
成功返回空目录则会清除旧条目。

选定的供应商并发拉取目录。默认的实例内目录按供应商完成时发布结果。
跨实例共享进程内目录时，克隆 `InMemoryModelsStore` 并通过
`models.set_in_memory_models_store(store)` 接入。刷新进行中，可从克隆的句柄
调用 `snapshot()` 读取已确认的条目。取消刷新会保留已确认的条目并放弃待完成工作。
原生供应商刷新成功后，将本次检查时间写入 `ModelsStoreEntry::checked_at`。

文件型 `ModelsStore` 一次原子提交一个版本。选中聚合
`DynamicCatalogSource` 的刷新也会提交一份快照，使来源覆盖同时应用到对应供应商。

### OpenRouter 账号目录

向 `catalog::personalize_openrouter_catalog` 传入自有目录记录、OpenRouter 的
`/api/v1` 基础地址或地区端点，以及选定的密钥。该函数根据 `/models/user`
筛选聊天模型并应用账号限制和价格，图像及分类记录原样返回。输入与输出费率已知时，
缺省缓存费率按零处理。缺少输入、输出费率或只收到占位费率时，价格保持未知。

传入前可用 `CatalogModel::parse` 校验完整的来源记录。调用方安排刷新，并将快照
按对应的密钥和端点保存。

### Radius 网关目录

简单聊天调用会传递请求中的推理档位。省略 `maxTokens` 时由网关决定上限。
单次调用可通过 `Request::with_auth_env` 设置 `PI_CACHE_RETENTION=long`。
显式设置的 `Request::cache_retention` 优先于环境值。

Radius OAuth 从已配置网关的源地址请求 `/v1/oauth`、`/v1/oauth/device` 和
`/v1/oauth/token`，依次用于发现、设备授权和令牌交换。通过
`RadiusOAuthProvider::new_with_gateway` 配置的网关应在根路径提供这三个入口。
宿主可在登录方式选择和浏览器发现阶段取消，终止后续交换。

浏览器授权端点和设备验证地址必须是绝对 HTTP(S) URL。Radius 先规范化地址再展示。
浏览器登录用 OAuth 参数替换端点的查询串，并保留片段。地址无效时直接结束登录，
不会展示链接或交换令牌。

Radius 完成令牌交换后才向浏览器回调发送响应。交换成功返回 HTTP 200，失败返回
HTTP 502 和固定提示。回调响应关闭连接，下一次登录可使用新连接访问同一回环端口。

Radius 的聊天鉴权复用门槛和显式最低有效期都增加 60 秒，自定义供应商 ID 也适用。
`expires_at` 保存网关返回的实际到期时间。默认查询可使用有效期较短的新访问令牌，前提是
存储确认写入时令牌仍有效。

默认 Radius 网关从包内目录开始。自定义网关初始目录为空，只恢复同源的缓存。
注册供应商后，可以用下面的函数只刷新 Radius。启动时传 `false` 恢复缓存。
用户发起联网刷新时，传 `true`，SDK 会使用已配置的凭据读取网关目录。

目录刷新会复用距离实际到期还有 60 秒以上的 OAuth 凭据。达到该门槛时，
SDK 先轮换凭据并等待存储确认写入，再请求 `GET /v1/config`。有效期较短的新令牌
只要仍有效，就可以用于该请求。通过 `Models::refresh_with` 取消会停止等待，
并阻止后续目录发布。已经开始的轮换仍可保存新凭据。令牌交换或写入失败时保留旧目录。
多个 Models 实例共享凭据存储时，OAuth 轮换由存储串行执行。共享的 `ModelsStore`
已提交新版本后，迟到的旧响应不能覆盖目录。

若旧版 Pi 把目录保存在 Radius OAuth 条目中，注册内置网关后，将旧凭据文件里
`radius` 对应的 JSON 对象传给
`models.import_radius_catalog(&pi_radius_credential_json).await?`。接入
`ModelsStore` 后，调用会先保存导入的聊天模型，再发布到内存。
导入会跳过无效记录，且只接收与已注册网关同源的基础 URL。现有缓存优先，空缓存也算。
导入只读取调用方传入的字节，无需访问网络或原生凭据存储。宿主另行配置 Radius 访问凭据。

若 Pi 已有 `models-store.json`，可把其中的 `radius` 条目传给
`Models::import_radius_models_store`。它导入同源聊天和分类模型，并保留显式空目录。
宿主可用 `providers::collection::register_builtin_radius` 单独注册 Radius。
Coding Agent 在用户配置迁移中使用这些接口。
[产品迁移](../../opi-coding-agent/README.zh.md#迁移-pi-radius-配置)

刷新后的目录可以同时包含聊天和分类模型。用 `Models::classifier_model("radius", id)`
选择分类模型，或用 `Models::get_available_classifiers(Some("radius"))` 查看可用记录。
分类请求使用该网关的凭据，向目录公布的基础 URL 下的 `/decision` 发送 POST。

```rust
use opi_ai::{Models, ModelsError, ModelsRefreshOptions, RefreshReport};

pub async fn refresh_radius(
    models: &mut Models,
    allow_network: bool,
) -> Result<RefreshReport, ModelsError> {
    models
        .refresh(ModelsRefreshOptions {
            providers: Some(["radius".to_owned()].into_iter().collect()),
            allow_network,
            ..Default::default()
        })
        .await
}
```
