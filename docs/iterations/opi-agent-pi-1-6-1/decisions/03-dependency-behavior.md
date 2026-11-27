# 三份上游包的第三方依赖分别决定哪些可观察行为

Type: research

Label: wayfinder:research

Status: resolved

Owner: Luiz / Codex

Blocked by: —

## Question

以 Pi 1.6.1 为准，清点 AI、Telemetry、Schema 的直接第三方生产依赖、开发对照和随包代码。对照 Rust 已有实现与替代依赖，以代表性输入说明怎么验证它们，哪些差异需要另立契约？

固定 package.json、lockfile、Rust manifest、实际调用或测试。覆盖协议 SDK、认证、HTTP 代理、增量 JSON、格式校验及遥测适配器。输出包含每个依赖的角色、Rust 对照、已核对范围和可重复探针。

[Pi packages/ai/package.json](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/package.json) · [Pi packages/telemetry/package.json](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/telemetry/package.json) · [Pi packages/schema/package.json](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/schema/package.json) · [crates/opi-ai/Cargo.toml](../../../../crates/opi-ai/Cargo.toml) · [crates/opi-telemetry/Cargo.toml](../../../../crates/opi-telemetry/Cargo.toml)

## Answer

Pi AI 的运行时清单声明 11 个依赖，其中 2 个是仓内的 Schema、Telemetry，9 个来自第三方。版本按实际调用包和锁文件路径核对；https-proxy-agent 的 9.1.0 在 workspace 的嵌套锁记录中。Google 的 google-auth-library 为传递依赖，OpenAI 的 ws 和 zod 属可选 peer。[AI manifest](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/package.json#L81) · [根锁中的 workspace](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/package-lock.json#L6256)

| 第三方依赖 | 实际作用和 Rust 对照 | 验收样本 |
|---|---|---|
| @anthropic-ai/sdk 0.129.0、openai 7.59.0、@google/genai 3.6.1 | 负责 Anthropic Messages、OpenAI Chat/Responses/Azure、Gemini/Vertex 的请求或流，具体认证、重试和流转换由两层代码共同决定。Rust 用各 provider 模块显式投影并读响应。 | 本地对端送首帧前错误、重试后成功、流中错误；核对请求体、回调、重试计数和终止事件。[Pi Messages](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/api/anthropic-messages.ts#L768) · [Pi Google](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/api/google-generative-ai.ts#L101) · [Rust Chat](../../../../crates/opi-ai/src/api/openai_completions.rs#L1427) · [Rust Gemini](../../../../crates/opi-ai/src/api/gemini.rs#L1535) |
| @aws-sdk/client-bedrock-runtime 3.1127.0、@aws-sdk/credential-provider-node 3.972.82 | 发送 ConverseStreamCommand、解码事件及异常，按配置寻找凭据。Rust 分别维护事件帧和本地凭据来源。 | 分开验证帧、异常元数据、默认凭据链和显式凭据的优先级。[Pi Bedrock](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/api/bedrock-converse-stream.ts#L317) · [Rust 帧](../../../../crates/opi-ai/src/api/bedrock/event_stream.rs#L28) · [Rust 凭据](../../../../crates/opi-ai/src/auth/aws/local.rs#L612) |
| @smithy/node-http-handler 4.12.1、http-proxy-agent 9.1.0、https-proxy-agent 9.1.0 | Pi 的 Bedrock 路径按目标协议选择代理，还把同一 handler 交给凭据客户端。Rust 的 provider 与内置 AWS 凭据 HTTP 分别建 client，代理选择及环境优先级已有可定位差异。 | 本地代理记录 HTTP 的绝对 URL、HTTPS CONNECT 与 SSO 客户端的实际连接。真实套接字的跨端对照仍待执行。[Pi handler 选择](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/api/bedrock-converse-stream.ts#L232) · [Pi SSO 的代理断言](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/test/bedrock-proxy-credentials.test.ts#L91) · [Rust HTTP](../../../../crates/opi-ai/src/http.rs#L413) · [Rust 凭据传输](../../../../crates/opi-ai/src/auth/aws/source_http.rs#L128) |
| partial-json 0.1.7 | 作为旧辅助函数的容错回退。真实 provider 的增量参数扫描有独立状态机。Rust 也区分 preview 和 finish。 | 同一未结束字符串的尾空格，在辅助结果和流快照中的保留情况不同；最终执行前须完整解析。[Pi 辅助入口](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/utils/json-parse.ts#L129) · [Pi 流入口](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/utils/streaming-json.ts#L452) · [Rust 扫描器](../../../../crates/opi-ai/src/streaming_json.rs#L52) |

**Schema。** Pi 没有外部生产依赖。Ajv、ajv-formats、Zod、TypeBox 等作为开发或对照依赖；部分 TypeBox 格式检查和转换逻辑随源码交付，另附 MIT 通知。公开 compile 默认把 format 当作注解，AI 工具校验调用者显式传入 formats。Rust 的校验引擎已有 regress、URL 及 Unicode 相关实现。评估时分别验证普通 Schema 调用和 AI 工具调用。[格式入口](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/schema/src/formats/index.ts#L1) · [TypeBox 许可](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/schema/THIRD_PARTY_NOTICES/typebox-LICENSE) · [AI 工具入口](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/utils/validation.ts#L15) · [Rust 格式](../../../../crates/opi-ai/src/schema/formats.rs#L514)

**Telemetry。** Pi 的 manifest 只有开发依赖；随包有空实现和内存实现，OpenTelemetry、Sentry、采样及导出由宿主适配。Rust 有显式上下文、内存后端及可选 tracing；opi-ai 的默认 features 又会启用 tracing 桥。对齐的对象是适配器看到的数据、时序、传播和查询输出。[Pi 宿主契约](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/telemetry/README.md#L125) · [Rust backend 依赖](../../../../crates/opi-telemetry/Cargo.toml#L12) · [AI 默认 features](../../../../crates/opi-ai/Cargo.toml#L15)

**本次探针。** 独立研究使用本地 Pi 源码、Node 24.13.0。未闭合输入 `{"s":"x ` 在旧辅助函数中得到 `{"s":"x"}`，增量流预览保留尾空格，finish 报 argumentsError。未启用 formats 时，date 接受 2023-02-29；显式启用后拒绝它、接受 2024-02-29。另核对了环境代理对 HTTP、HTTPS 与 bypass 的选择，以及内存 span 的回调返回值和父子 ID。以上是上游单侧观察。生产云 SDK 内部及跨端行为的逐项等价仍需固定输入和双端结果。
