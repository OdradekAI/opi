# 校验工具参数、回放上下文与观察请求

[English](utilities.md) · [SDK 快速开始](../README.zh.md#快速开始)

## 校验最终工具参数

注册工具时，用 `schema::compile_tool_schema` 编译每个可信工具的 JSON Schema。
需要流式预览时，按 `content_index` 为每个工具维护一个
`ToolCallArgumentsStream`，追加对应的 `ToolCallDelta` 片段。
渲染时调用 `snapshot()`。预览可能不完整，也可能落后于收到的原始文本。
等聊天成功结束后，再决定是否执行工具。

`message::parse_streaming_json` 预览一次传入的完整前缀。尚未收到值的成员
会省略，未闭合字符串末尾的空白会裁掉。`ToolCallArgumentsStream` 的预览
保留这些空白，并保存原始片段供最终解析。

界面需要按路径更新时，使用 `streaming_json::StreamingJsonParser`。
每个工具内容索引各持有一个实例。每次 `append` 返回按顺序生成的
`JsonChange::Set` 和 `JsonChange::Append`。路径包含成员键和从零开始的数组索引，
空路径表示根值。分隔符结束数字或字面量时才发出对应变更。
深度为 32 的容器关闭时发出完整子树，Unicode 代理对完整时发出字符。
解析器发布有限 JSON 数值，物化值最多包含 128 层容器。

读取完整的 `ToolCallDeltaPartial` 会把各工具的参数前缀展开为该事件时点的消息。
逐增量读取完整预览会反复复制不断增长的前缀。界面每次增量都要刷新时，可以将解析器
产出的路径变更应用到已有的参数值。
如果接收方需要转换过工具参数的完整消息，可在同一次回复中复用
`stream::ToolCallArgumentMapper`。它对新预览应用同一个转换，并复用未变化的结果。
可以用 `map_into` 写入已有消息并复用该消息的缓冲区。
只需一个工具槽时可用 `map_argument(partial, index)`。
可用 `with_string_field_transform(|key, text, unchanged| ...)` 直接处理 Responses 语法预览的属性名和解码文本。
第三个参数是此前原样接受的 UTF-8 前缀字节数，零表示需要检查整个字段。
返回 `None` 保留原预览，返回 `Some(value)` 替换该属性值。其他预览仍走原有的 JSON 转换。
Responses 按内容索引交织交付普通函数和语法工具。语法增量携带该工具声明的输入属性
下的 JSON 转义片段。语法输入关闭前，事件时点的预览也是完整 JSON 对象。最终工具
调用在该属性下交付全部输入。

收到 `StopReason::ToolUse` 后，将每个最终 `ToolCall` 与此次请求启用的工具对照
校验。校验通过后，把归一化的对象传给 handler。应用负责判断是否允许执行。
每次调用都要用原有的 ID 和工具名补一条结果。被拒绝的调用可用
`ToolResultMessage::not_executed` 标记。
[完整工具循环](../examples/tool_loop.rs)

```rust
use opi_ai::message::ToolCall;
use opi_ai::schema::{CompiledSchema, ToolArgumentOutcome, validate_tool_call};
use serde_json::Value;

pub fn validated_arguments(
    call: &ToolCall,
    tools: &[(&str, &CompiledSchema)],
) -> Result<Value, Box<dyn std::error::Error>> {
    if call.arguments_error.is_some() {
        return Err("tool call has malformed final arguments".into());
    }
    let arguments = Value::Object(serde_json::from_str(&call.arguments)?);
    let ToolArgumentOutcome::Valid { normalized } =
        validate_tool_call(tools, &call.name, &arguments, None)??
    else {
        return Err("tool call arguments failed validation".into());
    };
    Ok(normalized)
}
```

示例需要 `serde_json = "1"`。解析错误标记、未知工具、无效 Schema 或参数不匹配
都会阻止执行。校验器可转换支持的值并返回新对象，原始调用可继续保存在历史中。

要在生成时约束参数，可给 `ToolDef::constrained_sampling` 设置
`ConstrainedSampling::JsonSchema`。`StrictPreference::Require` 会在路由或 Schema
不支持时拒绝请求，`Prefer` 可以回退到普通参数生成。两种模式都要校验最终调用。

严格投影要求每个 Schema 节点声明类型、`anyOf` 或 `enum`，将可选属性转为可空，
并把全部属性名列入 `required`。Gemini 和 Vertex 默认根据模型 ID 为 Gemini 3
及后续版本启用严格能力，目录中的 `supportsStrictMode` 优先于版本判断。
在 Rust 构造模型时，可用 `WireCompat::GoogleGenerativeAiConfigured` 或
`WireCompat::GoogleVertexConfigured` 设置同一开关。
这两条 Google 协议将字符串和数值 `const` 投影成单值 `enum`。
Anthropic 提取根对象中支持的字段，保留嵌套约束和定义。工具参数校验仍使用注册时的原始 Schema。

工具参数归一化会在校验整数属性前，将有限数字字符串向零截断，例如
`"42.1"` 转成 `42`。各位置共用同一元素声明的数组可以转换并包装单值，例如
整数数组把 `"7.5"` 转成 `[7]`。元组要求数组输入。校验失败按顺序报告路径和
由 Schema 定义的原因。工具错误概述结构化字面量，省略参数原值。Agent 的工具注册与 `compile_tool_schema`
会启用标准格式校验。缺失引用只会在校验遍历到该引用时拒绝参数。使用
`$recursiveRef` 的声明需要迁移到 2020-12 动态引用，才能注册或从会话恢复工具。

字符串的 `minLength` 和 `maxLength` 按 Unicode 码点计数。在 `maxLength: 1`
下，预组字符 `é` 通过，`e` 后接组合重音 U+0301 会失败。工具参数在授权前按相同规则校验。

## 直接校验 JSON Schema

使用 `opi_ai::schema::builders` 构造 JSON Schema 对象，包括开放或封闭对象、
可选字段、元组和递归资源。Pi 的 `oneOf` 对应 `one_of`，`Optional` 对应
`Property::Optional` 或 `opt`。`obj` 保留 `__proto__` 等 JSON 字段名。
`properties` 按插入顺序序列化，生成的 `required` 会先按数值排列整数索引键。
构造器的 `default` 是注解，转换时缺失的字段仍然缺失。

也可向 `schema::compile` 直接传入普通 JSON Schema。
该入口在编译阶段报告缺失引用，默认把 `format` 作为注解。
`compile_with_formats(schema, true)` 启用 21 个内置格式检查。用 `standard_formats()`
可直接调用谓词，也可扩展或覆盖传给 `CompileOptions::formats` 的表。调用者提供的表
按照注册名称检查字符串输入。`iri` 只在输入少于 2,048 个 UTF-16 码元时替换
IPvFuture 主机。`compile_with_options` 也可按 URI 注册其他 Schema 文档。

默认版本是 2020-12。把 `CompileOptions::draft` 设为 `Draft::Draft7` 可采用
`$ref` 忽略同级关键字的规则。此选项适用于根声明与所有引用目标。此入口将
`$schema` 和 `$vocabulary` 视为元数据。按 URI 注册的自定义元 Schema 可供
`$ref` 引用。格式断言由调用者的 `formats` 表控制。Draft 7 的 `contentEncoding`
和 `contentMediaType` 是描述性注解，编码后的内容按字符串校验，转换后保留原文。

2020-12 的 `unevaluatedProperties` 与 `unevaluatedItems` 使用相同实例位置上
校验成功的应用关键字产生的注解。声明这两个关键字之一的子 Schema 先校验自己的
范围，成功后再向上层应用关键字贡献注解。`dependentSchemas` 会贡献此类注解。
旧式 `dependencies` 只执行自身断言。公开接口通过校验结论和有序错误体现注解的影响。

引用离线解析，沿 `$defs`、`properties` 等 Schema
关键字索引命名资源和锚点。显式 JSON Pointer 也可以选择注解数据里的对象。
带盘符的文件 URL 在查找时保留主机。类型数组中的已识别成员可以匹配输入，
未知名称和非字符串成员各自匹配不到 JSON 值。生效的 `properties` 条目需要
对象或布尔值，否则编译返回带该条目指针的 `SchemaError::InvalidSchema`。

`CompiledSchema::check` 按输入原值校验。`errors` 按顺序返回所有报告的错误，
包括 JSON Pointer、关键字和原因。直接校验的原因可以引用声明中
`const` 与 `enum` 的字面量。`first_error` 返回这份报告的首项。
`coerce` 返回转换后的副本，供调用者校验。转换探针使用原文档的引用上下文。
Draft 7 的校验忽略 `$ref` 的同级关键字，转换对象时仍可能使用同级的
`patternProperties`。其中的无效匹配模式会在转换阶段返回 `SchemaError::Regex`。
两种 Draft 的数组转换都可以用 `prefixItems` 作为转换提示。这些方法保留输入值。

Rust 的构造、校验和转换使用 `serde_json::Value`。迁移 Pi 的
`unsafe<T>(schema)` 时可以直接传入 JSON 声明。Pi 在运行时原样返回声明，
`T` 决定 TypeScript 的类型窄化。Rust 调用先执行 `coerce`、校验转换值，
再用 `serde_json::from_value::<T>` 得到调用者选择的类型。反序列化仍可能失败。
例如 `[256]` 可以通过整数数组 Schema，但超出 `Vec<u8>` 的元素取值范围。

Pi 的 `bigint`、`bytes` 和 `undefined` 指 JavaScript 宿主值。只接受其中一种
宿主类型的声明会拒绝 Rust JSON 实例。混合声明中的 JSON 分支仍可匹配。
Pi 可先转换到宿主分支时，Rust 可能转到 JSON 分支。例如输入 `"3"` 时，
`anyOf: [{type: "bigint"}, {type: "integer"}]` 在 Pi 返回 `3n`，在 Rust 返回
JSON 数字 `3`。

跨端传输时，原生整数范围内可用 `integer`，更大的整数可用十进制字符串。
字节可用元素为 0 到 255 的整数数组，反序列化为 `Vec<u8>`。JavaScript 的
`JSON.stringify` 会把普通 `Uint8Array` 写成以数字为键的对象，遇到 `bigint` 则
抛出异常。Rust 可用 `Value::get` 区分缺失字段和显式的 JSON `null`。
JavaScript 序列化会省略对象中值为 `undefined` 的字段，在数组中写成 `null`，
顶层 `undefined` 则没有 JSON 文本。

以 `serde_json` 原生整数表示的值在校验、转换和序列化中保留精度。例如
`18446744073709551600` 会保留为该无符号整数。JavaScript 调用者把序列化后的
JSON 读为 `Number` 时，会按 binary64 舍入。超出原生 `i64` 和 `u64` 范围的
整数字面量由普通 Serde JSON 解析器按可表示的有限 binary64 值读取。

## 保存和回放对话

用 `transcript::normalize_context` 构建 `TranscriptContext`。发起续轮前，按原有
顺序保存助手消息和对应的工具结果。用 `append_system_change` 在指令或工具发生变化
的位置记录变更。可用 Serde 序列化规范化的 `TranscriptContext`，再恢复为下一次的
`Request::context`。

切换供应商续聊时，选取目标供应商的 `ChatModelRecord` 并复用保存的记录。SDK 按
目标协议一起映射工具调用和结果 ID。推理签名由原协议、供应商和模型共同绑定，切换
任意一项都会从投影历史中移除不适用的推理和思考签名。可通过 `replay::project_replay`
检查转换。对于禁止在错误结果内附图的协议，`replay::split_error_tool_result_images`
会生成带原位占位的文本及有序的附件。

`transcript::resolve_transcript_tool_placement` 可查看历史对应的顶层工具及其覆盖
的系统消息数。只支持追加的路线发包前忽略无效变更，把截至最后一次有效移除或同名
重声明的状态放到顶层，之后的新增保留在原位置。支持 `additional_tools` 的
Responses 路线在消息中声明初始和替换定义，真实移除以指令告知模型。

将 `Request::projection.replay` 设为 `ReplayProjection::Strict` 可拒绝有损回放。
将 `Request::projection.temporal` 设为 `TranscriptProjection::Strict` 可要求保留
系统消息和工具变更的位置。路线只能以文字表达工具移除时，时间严格模式会拒绝该
请求。拒绝发生在解析凭据、调用载荷回调和发包之前。实际转换记录在返回消息的
`projection` 字段。

## 估算消息历史占用的上下文

对规范化历史调用 `context::estimate_context_tokens(None, transcript.messages(), &[])`。
`ContextUsageEstimate` 返回总量、锚点的供应商用量、估算的尾部用量，以及锚点从零
开始的消息索引。无锚点时估算完整历史。独立的系统指令和工具声明可以通过第一个
和第三个参数传入。如果需要体现它们在历史中的位置，先规范化这些输入。

`estimate_text_tokens` 按 3.5 个 UTF-16 单元估算一个 token。
`estimate_text_and_image_content_tokens` 接收 `TextAndImageContent::Text`、
`Input` 或 `Output`。每张图按 4,800 个单元计，用户、助手和工具结果消息各自
汇总后向上取整一次。`estimate_message_tokens` 分别取整系统消息的渲染文本、
新增工具声明和移除引用。最终工具参数按紧凑 JSON 计量，红化推理按占位文字计量。
原始参数和密文仍可回放。

`calculate_context_tokens` 优先使用独立上报的正数总量，否则使用四个已知父桶的
合计。推理和一小时缓存写入是子项。总量为零或缺失且父桶不全时结果为零。可用
锚点来自用量为正、时间戳大于或等于所有前序消息、且结束原因在 `Error` 与
`Aborted` 之外的助手消息。把较新的摘要插入旧回复之前，可以使该回复的用量
失效。此时使用较早的有效锚点或估算现有内容。

## 选择请求选项

在 `Request` 上设置通用调用参数。`Models::stream_simple` 将 `SimpleOptions` 的
显式字段覆盖到请求上，省略的标量覆盖项沿用请求值。已注册的原生适配器还通过
`NativeOptions` 接收类型化协议选项。

用 `request_options::clamp_max_tokens_to_context` 在发送前查看上下文上限。
聊天模型注册要求正数上下文窗口。中性调用先根据历史估算和安全余量收紧上限，
再应用协议规则。例如普通 Responses 会将低于 16 的正数上限提高到 16。
类型化原生调用可以显式设置协议上限。`request_options::resolve_sampling_params`
选定模型支持的推理档位，依次合并模型、档位和调用的采样值。OpenAI Chat 和
Responses 用该结果构造请求体。显式空对象保留下层的值。

`request_options::thinking_budget_for_level` 对 `xhigh` 和 `max` 使用 `high` 档预算。
OpenAI Chat 的原生入口可为这两档分别设置预算。使用数值预算的旧式 Anthropic
模型在中性入口保留调用者所选档位的预算，再应用模型和上下文上限。计算会为回答
预留最多 1,024 tokens。计算结果为零时，已启用的 Anthropic 思考使用供应商的
1,024-token 默认预算。Anthropic Messages 只发送调用方元数据中字符串类型的
`Request::metadata["user_id"]`。

用 `CacheRetention::Disabled` 在 Anthropic Messages 中禁用缓存，对应 Pi 的
`cacheRetention: "none"`。`CacheRetention::None` 沿用适配器默认值。

## 观察请求与处理失败

在支持这些功能的 adapter 上，`Request::callbacks` 可获取投影后的请求体、响应
头和解析后的原始事件。`with_on_payload` 可以观察或替换请求体。
`with_on_response` 提供 HTTP 状态和响应头。`with_on_raw` 在映射为公开
事件前接收解析后的供应商事件。HTTP 观察器逐项交付标头，按 Latin-1 解码字节值。
用 `headers_to_record` 将类型化的 HTTP 标头映射转为 Fetch 风格的记录，普通重复
字段以逗号和空格连接，`set-cookie` 保留最后一项。用 `merge_provider_header_sources`
合并允许空值删除的标头选项，由适配器校验最终发包值。

Anthropic Messages、OpenAI Chat、OpenAI
Responses 和 Azure Responses 在限量读取错误正文之后、决定重试之前调用响应
观察器。成功时在读流之前调用。Bedrock 每次尝试都在读正文之前报告响应头。
Gemini 和 Vertex 只报告失败状态，头部列表为空。回调出错会终止调用并
阻止自动重试。需要记录请求
span 和指标时，将应用的观测上下文传给 `Request::telemetry_context`。

聊天失败时，通过 `CallFailure::cause()` 读取错误，需要时用 `message()` 保存
已生成的部分。用 `message::is_context_overflow` 检查供应商错误与可选的模型窗口。
窗口计量使用输入和缓存读取。正常结束时，两者之和须严格超过窗口。`Length`
则要求零输出且占用至少 99% 的窗口。`message::get_overflow_patterns()` 提供有序、
只读的供应商正则，供诊断测试使用。完整判定还包含限流排除与 Cerebras 特例。

成功返回 `Length` 时，`message::is_recoverable_length` 比较已上报的输出与
按上下文收紧之前的原始正上限。显式零可判为可恢复，未知用量保留未知状态。
调用方可用这些结果决定是否缩短上下文并重试。
失败时，可将失败消息传给 `retry::classify_whole_call_retry`，区分瞬时错误、取消、
配额耗尽或上下文溢出。
每次整次调用重试都会发起一次新的生成。[取消与清理](transport.zh.md#结束或取消聊天调用)

## 标识调用应用

用 `Models::set_chat_identity(Some(identity))` 设置聊天默认身份。单次调用用
`Request::with_client_identity(identity)`，按字段覆盖集合中的设置。
`Attribution::Disabled` 清除从集合继承的归因。`set_chat_identity(None)` 清除
集合对后续调用的默认设置。

OpenAI Chat Completions、普通 OpenAI Responses、Anthropic Messages 和 Gemini
GenerateContent 使用这些默认值。供应商配置、模型和调用的标头优先。
协议适配器支持显式删除可编辑标头，并保护供应商管理的鉴权和身份标头。

`identity::ClientIdentity` 可生成简短或详细的 Opi SDK `User-Agent`，也可使用
调用者提供的字符串。`identity::SDK_VERSION` 来自 crate 清单。设置
`Attribution::App` 可在 OpenRouter 发送应用标题、来源链接和分类，在 NVIDIA
发送调用来源，在 OpenCode 发送客户端名称。OpenCode 的聊天会话标头来自
`Request::session_id`。
