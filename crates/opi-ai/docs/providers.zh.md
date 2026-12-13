# 选择 API 与接入端点

[English](providers.md) · [SDK 快速开始](../README.zh.md#快速开始)

以所选模型的 API 协议为准。同一个供应商 ID 可以使用多个协议，例如 GitHub Copilot
按模型选择 Chat Completions、Responses 或 Anthropic Messages。查看聊天模型的
`ModelInfo::wire_api`、`capabilities`、`base_url` 和 `compat` 可了解它使用的协议
和能力。先完成[供应商配置](provider-auth.zh.md)。

## GitHub Copilot 聊天标头

供应商 ID 为 `github-copilot` 的线路会生成 Copilot 聊天标头。
`X-Initiator` 取线路保留或折叠 system 消息后的最后一个角色。任意用户消息
或工具结果包含图片时发送 `Copilot-Vision-Request`。两项判断都读取协议回放
和载荷回调前的历史。支持视觉的 Copilot Responses 请求保留工具输出中的图像块
及其调用 ID。

目录提供客户端和编辑器身份。自定义记录缺少这些字段时，使用配置的
`ClientIdentity` 或 SDK 默认的 `User-Agent`。SDK 保护目录身份和动态标头，
拒绝调用或回调覆盖。可通过模型元数据配置客户端身份，通过
`Request::with_client_identity` 配置回退身份。普通应用标头仍支持设置、删除和变换。

`opi_ai::api::github_copilot_headers` 公开 `infer_copilot_initiator`、
`has_copilot_vision_input` 和 `build_copilot_dynamic_headers`，无需启用传输 feature。
这三个函数直接读取调用者提供的消息切片。

## 接入兼容端点

如果服务接受 OpenAI 风格的聊天请求，可以复用 Chat Completions adapter。
例如传入 `local_models("http://127.0.0.1:11434/v1", id, key)?`，其中 `id`
是服务实际提供的模型 ID。上下文和输出上限以服务配置为准。传入服务的 API key，
无需密钥的本地服务可以使用占位值。将返回的集合、供应商 `"local"` 和模型 ID
传给[快速开始中的 `ask`](../README.zh.md#快速开始)。

```rust
use std::sync::Arc;

use opi_ai::http::HttpClient;
use opi_ai::providers::openai::OpenAiChatProvider;
use opi_ai::{
    AuthProvenanceSource, AuthScheme, ModelCapabilities, ModelInfo, Models,
    RegistrationError, StaticAuthResolver, WireApi,
};

pub fn local_models(
    api_base: &str,
    model_id: &str,
    api_key: String,
) -> Result<Models, RegistrationError> {
    let model = ModelInfo::new(
        model_id,
        model_id,
        WireApi::OpenAiCompletions,
        ModelCapabilities::new(32_768, 4_096).with_streaming(true),
    )
    .with_base_url(api_base);
    let provider = OpenAiChatProvider::for_route(
        Some(api_base.into()),
        "local".into(),
        Default::default(),
        vec![model],
        Arc::new(HttpClient::new()),
    );
    let resolver = StaticAuthResolver::new(AuthScheme::Bearer, api_key.into());

    let mut models = Models::new();
    models.register_route(
        Box::new(provider),
        Arc::new(resolver),
        AuthProvenanceSource::Static,
        Default::default(),
    )?;
    Ok(models)
}
```

显式给模型设置以 `/v1` 结尾的 API base 时，SDK 会追加 `/chat/completions`。
如果服务使用不同的路径或字段名，用 `ModelInfo::with_compat` 设置
`WireCompat::OpenAiCompletions`。常用排查字段包括 `chat_completions_path`、
`max_tokens_field`、`usage_in_stream` 和 `supports_finish_reason`。
应用自定义请求头通过 `Request::extra_headers` 传入，认证由 resolver 配置。

## 使用推理和原生选项

在 `Request::thinking` 中设置 `enabled: true` 和所需的 `ThinkingLevel`。
可用级别由模型的 `thinking_level_map` 提供。简单调用按模型映射选择级别，
必要时调整到相邻的可用级别。例如某些 Gemini 或 Vertex 模型必须开启推理，
关闭推理的请求会使用模型支持的最低级别。

简单调用在省略 `Request::max_tokens` 时使用模型的输出上限，再按估算的剩余上下文
收紧上限。Radius 等 Pi Messages 路由、原生调用和直接调用使用对应 adapter 的预算规则。支持
`Request::sampling_params` 的 Chat Completions 和 Responses adapter 逐键合并参数，
依次应用模型默认值、实际推理级别的覆盖值和请求参数。空 map 会保留继承的键。

模型支持相应的提示缓存时，可将 `Request::cache_retention` 设为 `Short` 或 `Long`。
`Disabled` 禁止发送缓存和会话亲和性提示，`None` 沿用供应商默认行为。使用会话
亲和性的路由应在同一会话的多次调用中复用 `Request::session_id`。[用量与缓存计价](cost-pricing.zh.md)

内置 Mistral 目录使用 `WireApi::MistralConversations`，以 Bearer 凭据发送
`POST /v1/chat/completions`。类型化的 `api::mistral::MistralOptions` 控制
工具选择、推理强度与提示模式。简单调用根据模型档位映射发送
`reasoning_effort`，支持推理但没有档位映射的模型使用 `prompt_mode`。
`providers::mistral::mistral_provider` 工厂提供独立的 OpenAI 兼容 Chat 路线。

原生路线需要模型设置 `supportsStrictMode: true` 才能启用工具的严格 JSON Schema
采样。默认情况下，偏好严格模式的工具发送原始 Schema，强制严格模式的工具在载荷
回调和 HTTP 发包前失败。设置 `supportsMidConvoSystemMessages: true` 可保留后续
系统指令的位置。两项均可在目录的 `compat` 中声明，也可在 Rust 模型记录上使用
`WireCompat::MistralConversationsConfigured`。

启用缓存且会话 ID 非空时，原生路线生成 `prompt_cache_key` 与默认的 `x-affinity`。
模型标头和可空的调用标头可覆盖或删除亲和标头。User-Agent 由客户端身份提供。
调用仍有效且成功响应带有响应体时，SDK 在响应回调之后、SSE 内容事件之前发出 `Start`。
取消时保留已收到的部分内容和用量。调用方可用 `result_after_cleanup()` 等待清理。

Radius 等 Pi Messages 路由使用 Bearer 凭据发送 `POST <base>/messages`，携带有序的
Pi 消息历史。后续系统更新用 `toolsRemoved: [{"name":"tool"}]` 表示移除工具。
助手历史中的用量包含各类 token、总量和费用。原生工具选择及 `?debug=1` 由
`api::pi_messages::PiMessagesOptions` 控制。调用方可设置客户端身份，通过
`RequestCallbacks::with_chat_headers` 覆盖或删除普通标头，并通过鉴权入口提供 Bearer 凭据。

网关发送 `start` 时 SDK 才发布启动事件。首个结构化 `done` 或 `error` 结束这一流。
内容开始帧可使用已有索引，或在末尾追加下一块。工具结束帧用网关的最终参数更新已开始的
工具块。终态保留网关上报的用量、费用、实际响应模型、响应 ID 和重写元数据。
失败或取消时，`CallFailure` 携带已收到的部分回复。调用方可用
`result_after_cleanup()` 等待清理。

Responses 的函数参数完成帧按输出索引提供完整文本，可以补发后缀或替换已收到的
参数。工具条目结束帧与开放条目类型一致时，沿用已确立的工具身份交付参数。
缺少输出索引的帧无法更改函数调用。
若终态列表提供完整参数、身份与开放条目一致，且该条目已完成或沿用旧版无状态格式，
SDK 可以从终态列表补齐结束事件。输出触及上限时，终态保留两个已知 ID 供后续回放，
开放的参数仍作为部分输出交付。Anthropic、Bedrock 和 Pi Messages 在工具调用终态
仍有未关闭工具块时报告失败。

普通 OpenAI Responses 路由（包括自定义路由）取会话 ID 的前 64 个 Unicode 码点生成
`prompt_cache_key`，显式空 ID 生成空键。模型的 `promptCacheKeyMode` 可设为
`auto`（默认）、`enabled` 或 `disabled`。模型级 `disabled` 省略自动生成的键。
`CacheRetention::Disabled` 同时省略自动键与亲和标头。会话 ID 非空时，
`openai` 格式发送 `session-id` 和 `x-client-request-id`，`openai-nosession`
只发送 `x-client-request-id`，`openrouter` 只发送 `x-session-id`。标头使用完整 ID。
已保存的 opi 模型目录中，映射路由仍遵守显式 `sendSessionIdHeader: false`，省略自动生成的会话亲和信息。

用 `ProviderHeaders::try_for_openai_responses` 验证显式路由标头，传给
`OpenAiResponsesProvider::for_route`。`Models::stream_simple` 和经 resolver
鉴权的 `Models::stream` 及 `Models::prepare_call` 都忽略大小写，依次合并路由、
resolver、模型和调用选项，并保留
胜出的拼写。`Models::stream_direct` 依次应用模型默认值、自动亲和标头、路由
和调用选项。覆盖时使用文档给出的小写名称。按 Pi 使用的 OpenAI SDK 行为，
不同大小写的拼写在组装阶段可以共存，HTTP 名称规范化时按插入顺序确定最终值。

实现 `AuthResolver::resolve_scoped_chat`，可根据所选模型和当次调用的环境提供标头，
返回 `opi_ai::auth::ResolvedChatAuth::new(auth, headers)`。
默认实现委托 `resolve_for_endpoint`，返回空的额外标头列表。每次逻辑调用解析一次，
同一次准备后调用的各次尝试复用解析结果。适配器在转换和 payload 回调之前拒绝 resolver
提供的受管标头。凭据应保存在 `ResolvedAuth`。可编辑的标头遵循普通 HTTP 重定向规则，
重定向后可能到达其他源。

用 `RequestCallbacks::with_openai_responses_headers` 在单次调用中移除字段。
它的条目在 `Request::extra_headers` 之后应用。`None` 移除标头，
`Some(String::new())` 发送空值。JSON 缓存键继续由会话与缓存策略决定。

`RequestCallbacks::with_openai_responses_header_transform` 在 Models 的
resolver 返回后接收合并的选项，其中包含移除项。适配器等待回调返回，再把输出
应用到模型和亲和标头默认值，随后调用 payload 回调。省略选项可能恢复默认值，
返回 `None` 才会移除字段。每次逻辑调用执行一次回调。鉴权和供应商管理的
传输标头受保护，组装后标头回调仍在最终列表上运行。
`CacheRetention::Disabled` 允许显式提供的亲和标头。

Responses 经 resolver 调用 OpenCode Zen、OpenCode Go 或主机名恰为 `opencode.ai`
的端点时，用非空会话 ID 生成 `x-opencode-session`，其优先级低于路由、resolver、模型和调用
标头。禁用缓存时仍生成这个路由标头。使用供应商别名时，Models 以注册 ID 为准。
内置 OpenCode 路由的选项回调省略该字段时，
适配器会用会话 ID 补回。返回任意大小写的字段名和 `None` 可以移除，返回空字符串
会发送空值。自定义路由将返回的选项叠加到模型默认值上。之后运行的组装后回调仍可移除该字段。

Responses 标头把 Latin-1 字符编码成单字节，并去掉值两端的 HTTP 空白。JSON 缓存键
保留原有 Unicode 码点。超出 Fetch ByteString 范围的值会在 payload 回调之后、
发送 HTTP 之前产生已脱敏的请求错误。若需要在自动亲和开启时保留 Unicode
缓存键，可用当前格式生成的精确标头名提供有效替换值。

### 聊天标头选项与 OpenCode 路由

Anthropic Messages、OpenAI Chat Completions、普通 OpenAI Responses 和 Gemini
可使用 `RequestCallbacks::with_chat_headers`。调用选项在 `Request::extra_headers`
之后应用。`None` 移除字段，`Some(String::new())` 发送空值。设置 Responses 专用
选项或转换时，对应的通用设置由专用设置覆盖。

`RequestCallbacks::with_chat_header_transform` 在 Models 解析鉴权后接收合并的选项，
适配器等待它执行完毕才调用 payload 回调。准备后调用的各次尝试复用转换结果。
注入鉴权的直接入口只应用显式选项，不调用此转换。组装后标头回调仍可编辑最终的
`x-opencode-session`。

通过 resolver 调用 OpenCode Zen、OpenCode Go 或主机名恰为 `opencode.ai` 的端点时，
非空会话 ID 生成 `x-opencode-session`。路由、模型和调用选项依次覆盖它。内置工厂
在返回的选项未包含该名称时补回会话标头，注入鉴权直调工厂时也适用。任意大小写的
`None` 都会阻止回填。使用 `CacheRetention::Disabled` 时依然发送此会话路由标头。

OpenAI Chat Completions 和 Anthropic Messages 按精确拼写叠加后再编码，异写覆盖
可能使旧的无效值继续参与 HTTP 校验。Gemini 先按大小写合并并处理移除项。这些选项
路径把 Latin-1 字符编码成单个 HTTP 字节。无效值在 payload 回调之后、发送模型请求
之前产生脱敏请求错误。内置 OpenCode Messages 请求携带 `beta=true` 查询项。

Anthropic Messages 可通过 `AuthResolver::resolve_scoped_chat`、
`ProviderHeaders::try_for_anthropic_messages`、`ModelInfo::headers` 和
`RequestCallbacks::with_chat_headers` 设置 `anthropic-beta`。Models 每次逻辑调用
解析一次鉴权和可编辑标头。provider 配置按键的精确拼写覆盖 resolver 选项，保留键的
原位置。随后 Models 不区分大小写地合并模型和调用选项，后项优先。

Models 选项转换在 payload 回调前收到合并后的选项。转换省略 beta 时，恢复模型的
beta 或适配器默认功能。注入鉴权的直接调用应用模型和调用选项。payload 未提供列表时，
适配器先按精确拼写把选项叠加到模型默认值上，再按大小写折叠。

payload 回调收到的列表按逗号拆分，去除首尾空白并按原顺序去重。`None` 抑制生成的
列表，并移除匹配的默认标头。显式空字符串发送空标头。适配器从正文移除 `betas`，
并将最终列表写入单个 `anthropic-beta` 标头。回调删除列表或返回 `null` 时，
已配置的标头仍可提供原值。空列表会将该值覆盖为空标头。工作负载身份联合在缺少
所需 OAuth beta 时补入。无效的 payload beta 在任何网络请求前失败。保留在合并
输入中的无效配置标头可能在凭据交换完成后、准备生成请求时失败。错误会隐藏字段值。
受管鉴权、版本和传输字段沿用现有准入规则。

Anthropic Messages 的 payload 回调可将 `user_profile_id` 和 `workspace_id`
设为字符串。适配器从 JSON 正文移除这两个键，并将值写入
`anthropic-user-profile-id` 和 `anthropic-workspace-id` 标头。payload 中的值
覆盖同名默认标头。缺失或为 `null` 时沿用默认标头。空字符串发送空标头。
字段使用 Fetch 的标头编码，支持 Latin-1。无法编码的 payload 值在发起任何网络
请求前返回脱敏错误。这两个字段用于 Messages。federation grant 的 workspace
由 `ANTHROPIC_WORKSPACE_ID` 提供。

在 Messages 的 payload 回调中使用 `output_config.format` 设置结构化输出。
适配器也接受已弃用的 `output_format`，发送时将其移入 `output_config.format`，
保留 `effort` 和 `task_budget` 等设置。缺少 `output_format` 或其值为 `null` 时，
沿用回调返回的正文。两个字段同时提供格式对象时，在凭据交换或生成前返回脱敏请求
错误。线程选择使用回调原有的 `output_config`。匹配的线程回复可在格式冲突结束
调用前被占用一次。

`CacheRetention::Disabled` 省略 Anthropic 自动生成的缓存标记、会话亲和和消息线程。
会话缓存标记写入末条用户或系统消息的合格尾块。工具结果携带明确的成功或失败标志。
开启受管 effort 后，顶层 effort 固定为 low，每轮的实际强度由对应的消息标记承载。

### Anthropic 工作负载身份联合传输

令牌端点接受 HTTPS 和回环 HTTP。交换请求遵循 `HttpClient` 的重定向上限，
默认最多跟随 20 次同源的 301、302、303、307 或 308。301、302、303 将 POST 改为
无正文的 GET。307、308 保留方法和正文。协议、主机名或有效端口变化时，
在发送下一跳前返回经过脱敏的鉴权错误。端点或跳转目标包含 URL 用户信息时会被拒绝。

交换请求携带 SDK 的 beta 和 User-Agent 标头。交换成功后，受管 bearer 令牌、
模型和调用标头用于 Messages。这两条请求均通过 HTTP/1.1，使用已配置的代理和
客户端构建时固定的 TLS 信任。交换失败时在发送 Messages 前结束，
Messages 继续使用调用的既有重试预算。

### Anthropic 消息线程

每轮都提供非空的 `Request::session_id` 和完整本地历史。Anthropic Messages 在
`api.anthropic.com` 上默认启用服务器消息线程。对于会转发 thread 字段的网关，
可将 `AnthropicMessagesCompat::supports_message_threads` 设为 `Some(true)`。
用 `Some(false)` 可关闭线程。

payload 回调收到完整请求。回调后的固定设置和历史仍匹配上一次回复时，适配器只发送
新增消息。线程被拒绝后，适配器按原因重建线程或发送无线程的完整请求，最多重送一次。
诊断保留分类原因并脱敏服务端错误正文。传输重试沿用重送前的次数预算。

缓存预热可设置 `request.projection.disable_continuation = true`，发送完整历史并
保留真实会话的线程。会话结束时调用 `Models::cleanup_session_resources(Some(session_id))`
清除本地记住的回复和端点拒绝状态。服务器负责线程过期。

### 原生操作选项

需要 API 专属选项时，用 `Models::register_chat_api` 注册 `ChatApi`，保留该路由的
完整 `ChatModelRecord`，用注册返回的 handle 调用 `options(value)`，然后传给
`Models::stream` 或 `Models::complete`。适配器和选项类型须与 handle 一致。
模型记录带精确 API ID 时，还须匹配该 handle 和适配器的线路。

从 Pi `compat` 迁移时，通用选项可传给 `stream_simple` 和 `complete_simple`，协议
专属选项可传给 `stream` 或 `complete`。已有解析完成的凭据时用 `stream_direct`
或 `complete_direct`。每次 Rust 调用指定完整模型记录，并使用该 `Models` 实例中
注册的适配器。Bedrock 原生调用省略 `Request::max_tokens` 时，Claude 使用选定
模型记录的输出上限。

用 `BedrockOptions::request_metadata` 设置字符串键值，或用
`BedrockOptions::with_request_metadata` 显式发送空对象。键值直接交给
Bedrock 校验长度和前缀。载荷回调可添加 `guardrailConfig`，其中包含
`guardrailIdentifier`、`guardrailVersion`、`trace` 和
`streamProcessingMode`。适配器省略 guardrail 的空值和未知字段。
原始流回调会收到 guardrail trace。`guardrail_intervened` 或
`content_filtered` 以流错误结束，保留原始停止原因和已处理的用量。

如果希望通过目录查到供应商的模型，用 `Models::register_route` 注册供应商及其 resolver。
类型化 `ChatApi` 可通过 `Models::register_chat_api_route` 发布完整模型，
让 `opi-agent` 等调用方通过 `provider:model` 选择。同一供应商可在同一线路发布多个
类型化 API 的模型。发布的记录携带精确 `ApiId`，使用适配器提供的通用调用选项。
自行构造 `ChatModelRecord` 前，可用 `info.with_api_id(ApiId::new(id))` 选定适配器。
显式 ID 找不到匹配的活动适配器和线路时，调用在鉴权前失败。未指定 ID 的记录使用
供应商原有的线路分派。

同一供应商的 API 注册共用最近安装的 resolver。重新注册同一 API 时替换其发布的
模型，保留其他 API 的模型。在当前类型化目录中，同名模型使用最后一次发布的记录。
SDK 调用开始后即绑定适配器和 resolver。适配器可通过 `ApiKind::Custom(ApiId)`
报告精确响应标识。应用也可以注册图像生成、分类和延期响应适配器。

使用内置集合时启用 `builtins`，自行接入单个 adapter 时可选择对应的 `provider-*`
feature。[Cargo 功能选项声明](../Cargo.toml)

注册绑定已编译的 adapter。`Models::stream_simple` 会独立调度请求准备和生成，
调用方尚未轮询流时也能开始。请求 span 在构造时记录调用方请求的推理级别。
初始取消与选项检查通过后，adapter 在请求准备阶段应用相应的推理映射。

需要自行调度每次尝试并沿用 `stream_simple` 的中性选项处理时，可调用
`Models::prepare_simple_call_with_policy`。它应用相同的选项覆盖和模型默认值，
解析凭据，并在首次尝试前冻结调用。适配器未返回消息时，
`PreparedProviderCall::start_attempt_with_telemetry` 的合成失败消息携带请求所选
供应商、模型和 API 标识。启动流后在适配器返回助手消息前强制中止时同样适用。
取消请求令牌后，可用 `StartedChatStream::can_drain_cancellation` 判断已安装的
来源是否支持协作取消，再读取其取消尾部。

## 选择操作类型

| 任务 | 入口与输入 |
| --- | --- |
| 让聊天模型读图 | 选择 `capabilities.supports_images` 为真的聊天模型，将 `InputContent::Image` 放入用户消息。Bedrock Converse 需要字节或 base64 图像。 |
| 生成图像 | 用 `Models::image_model` 选模型，再调用 `generate_images`。内置图像生成使用 OpenRouter。`ImagesOutput::Image` 的数据以 base64 返回，解码可得到图像字节。 |
| 分类 | 用 `Models::classifier_model` 选模型，将状态和类型化问题传给 `classify`。按问题 ID 从 `ClassifierResult::answers` 读取 `ClassifierAnswer`。 |
| 读取延迟响应 | 保存已注册的延迟响应后端返回的 handle。[查询与取消延迟响应](transport.zh.md#deferred-transport-语义) |

图像生成和分类分别检查 `ImagesResult` 和 `ClassifierResult` 的 `error` 字段。
聊天、图像生成和分类各有自己的模型目录。[SDK README 示例](../README.zh.md#图像与分类)

传入参考图前，先查图像记录的 `input` 和 `input_limits`。OpenRouter 适配器按调用者
给出的顺序发送输入，具体支持情况由供应商判定。适配器总是请求图像输出，模型声明
支持文本输出时也请求文本。

分类时如需携带图像，先查模型记录声明的输入能力和限制，在
`ClassifierContext::images` 传入图像。TypeSafe System One 支持 PNG 或 JPEG。
Cloudflare Workers AI Clef 支持最多四张 PNG、JPEG 或 WebP。OpenRouter System One
的格式取决于所选模型。OpenAI Decisions 最多接受 128 张图像，需要 API key。

System One 通过评分题的 `criteria` 字段发送档位。答案校验失败时，结果仍保留响应
ID 和服务端报告的缓存用量。OpenRouter System One 也保留供应商报告的有效计费总额。

分类响应观察器在读取正文前收到每次尝试的状态和响应头。llama.cpp 仅对
`/completion` 请求发出通知。适配器在服务根地址、模型和已解析凭据相同的调用间复用
已取得的标签 ID。Bearer 或账号 ID 变化时重新查询。并发调用可以共用查询，各自持有
取消令牌。失败、取消或无法表示为单 token 的标签可在下次调用时重查。服务端原地更换
词表后，可注册新的 `LlamaCppClassifyApi` 读取该服务和模型的新标签 ID。

OpenRouter 图像观察器在重试前收到被拒绝的 HTTP 响应。收到成功状态时，先读取正文，
解析其中的 JSON，再通知观察器。空正文也通知观察器。JSON 语法错误在读取阶段报告。
响应结构错误保留此前解析的输出、响应 ID 和已知用量费用。观察器失败时也保留已读事实。
