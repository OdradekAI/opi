# HTTP、流式调用与延迟响应

[English](transport.md) · [SDK 快速开始](../README.zh.md#快速开始)

## 配置代理或自定义 CA

`HttpClient::new()` 默认直连。要采用进程的代理环境变量，将
`proxy_from_env()` 传给 builder。固定代理和绕过列表可以通过 `ProxyConfig`
指定。构建一次客户端，注册时传入 `Arc<HttpClient>`，后续请求即可复用连接池。
`host:port` 规则只绕过指定目的端口。URL 省略端口时，按协议的默认端口匹配。

### 从 Pi 迁移 TLS 信任配置

默认客户端加载完整的 Node v22.19.0 随包 CA 集合。访问 Z.AI Coding CN
的公共端点，使用现有模型凭据即可沿用默认信任配置。已有私有 CA 可在构建客户端时指定。

| Pi 配置 | Rust 客户端配置 |
| --- | --- |
| Node 随包根证书 | `HttpClient::new()` 或 `TlsOptions::new()`。 |
| `NODE_EXTRA_CA_CERTS` | 读取原 PEM 文件，将字节传给 `TlsOptions::with_extra_roots_pem`，扩充随包根证书集合。 |
| `NODE_USE_SYSTEM_CA=1` 或 `--use-system-ca` | 选择 `TlsOptions::use_host_system_roots()` 获取系统根证书快照。Node 将系统根证书加入随包集合，Rust 此选项单独使用系统来源。 |
| 显式替换 CA 集合 | 将 PEM 字节传给 `TlsOptions::with_explicit_roots_pem`。 |

默认 Rust 配置忽略进程中的证书环境变量。显式选用系统根证书时，
`SSL_CERT_FILE` 和 `SSL_CERT_DIR` 可覆盖系统来源。系统根集合为空或不可用时，
客户端构建会返回类型化错误。所选根集合仍执行证书链、主机名和有效期校验。
显式配置仅作用于当前客户端。

以下示例使用进程的代理配置，并将 PEM 字节指定的私有 CA 加入随包根证书集合。

```rust
use opi_ai::http::{HttpClient, HttpClientBuilder, proxy_from_env};
use opi_ai::tls::TlsOptions;

pub fn client_for_proxy(ca_pem: &[u8]) -> Result<HttpClient, Box<dyn std::error::Error>> {
    let tls = TlsOptions::new().with_extra_roots_pem(ca_pem)?;
    Ok(HttpClientBuilder::new()
        .proxy(proxy_from_env())
        .tls(tls)
        .build()?)
}
```

代理、重定向和 TLS 配置作用于当前客户端。WebSocket 升级复用代理和 TLS 配置，
并拒绝重定向。配置错误会在 `HttpClientBuilder::build()` 时返回。要设置请求超时，可传
`Request::timeout`，具体边界由 adapter 的传输规则决定。

传入的客户端未配置代理 URL 时，内置 Bedrock 也从注册时的 `AuthContext`
读取代理设置。根据模型 URL 的协议选择 `HTTP_PROXY` 或 `HTTPS_PROXY`，
再回退到 `ALL_PROXY`，并用 `NO_PROXY` 匹配模型的主机和端口。凭据作用域内的代理
配置优先于环境。AWS 凭据客户端使用独立的根证书，模型客户端的身份不会随请求转交。

内置 Bedrock 在凭据解析后为每次逻辑调用固定重试策略。注册时的
`AuthContext` 提供的 `AWS_MAX_ATTEMPTS` 可解析时，优先于所选 AWS 共享
profile 的 `max_attempts`。所选 profile 缺项或无法解析时，总次数默认为三次。
首次请求计入上限。模型 TLS 证书校验失败时，首次尝试即结束并返回网络错误。

同一 `AuthContext` 中的 `AWS_RETRY_MODE` 只要存在，就优先于所选 profile 的
`retry_mode`，包括空值。精确值 `adaptive` 会在收到限流响应后限制发送速率。
其余值选择 `standard`。同名键由共享配置文件覆盖共享凭据文件。自定义 context
若在 `env` 中过滤原始值，可通过 `AuthContext::env_raw` 提供原值。

内置重试采用 Pi 1.6.1 发布锁的 Smithy 常量。首次全抖动退避的上界为瞬态错误
50 毫秒、限流错误 1,000 毫秒，随后指数增长至 20 秒上限。
`SMITHY_NEW_RETRIES_2026` 对内置常量无影响。
`Models::prepare_call_with_policy` 使用调用者显式给出的策略。
[AWS profile 选择](provider-auth.zh.md#aws-profile-与元数据凭据)

响应同时包含 `retry-after` 和 `x-amz-retry-after` 时，Bedrock 采用传输层最先
交付的字段。重名的 `retry-after` 取首值。重名的 `x-amz-retry-after`
与锁定的 Smithy Node 传输行为一致，无法作为毫秒提示使用。首项不可用时使用抖动
退避。`retry-after` 可写秒数或 HTTP 日期，`x-amz-retry-after` 以毫秒计。
等待期间取消会阻止后续发送。

手动注册 `BedrockConverseStreamChatApi` 时，可通过
`BedrockProvider::with_retry_config` 显式指定模式、预算和退避常量。
设置 `SmithyRetryConfig::smithy_2026` 可选择 2026 常量。`Models` 的原生、direct
和简化入口均使用同一策略。每次逻辑调用由一层控制重试，各次尝试复用同一份解析
或注入的凭据。底层 `BedrockWireAdapter::stream_simple` 只发送一次已准备的请求。
`Models::prepare_simple_call_with_retry_limits` 允许 Agent 等嵌入方限定额外发送
次数，同时沿用已解析的 Smithy 策略。调用方与供应商的上限取较小值。

每次逻辑调用从 500 个重试令牌开始。2026 策略为可重试的瞬态错误扣 14 个，
为限流扣 5 个。流成功交接时返还最后一次重试的费用，首发成功则补 1 个，
余额上限为 500。自适应模式在首次限流后，等退避结束才读取令牌桶，等待
结束后再次检查，令牌可用时扣除一个。`RetryAdmission::delay_ms` 是退避时长，
随后等待发送令牌也可以取消。

首条 Bedrock 命令触发首选严格工具的限制时，可以重建一次。重建移除首选工具的
严格模式，保留必需工具的严格模式，并为新载荷运行回调。两条命令共用该调用的
重试配额和自适应限流器。每条命令从第 1 次尝试开始，使用新的
`amz-sdk-invocation-id` 和已配置的尝试上限，同一命令的重试沿用其 ID。
重建命令在载荷回调之后检查发送令牌。
如果重建命令收到可重试的响应，在退避期间取消会交付类型化取消错误，保留严格工具
降级诊断，并阻止下一次发送。

Anthropic 和 Bedrock 在同一进程共用严格工具限制记录，按 `session_id` 精确匹配。
同一会话的后续调用从首次发送起关闭首选工具的严格模式，保留必需工具的严格模式，
也不再产生降级诊断。构建首次载荷时读取记录，后续重试沿用这次选择。省略会话 ID
的调用每次从工具配置所设的偏好开始。记录最多保存 10,000 个 ID，满额后淘汰最早的一项。
Bedrock 在客户端错误响应中识别已建模的校验拒绝，包含网关使用的 422。
HTTP 401／403 仍为鉴权失败，429 由重试策略处理。Anthropic 重建请求即使在流开始前
失败，也会交付降级诊断。

Bedrock 依次选择已出现的 `x-amzn-errortype` 响应头、大小写无关的 JSON `code` 键
和 `__type`。已出现的空值或无效值同样占优先级。响应回调先于正文读取，
读取上限为 8 KiB 和一秒，较短的请求超时优先。无法解析 JSON 时按 HTTP 状态分类。
公开错误只携带已知服务名称和脱敏详情。HTTP 401 和 403 返回终态 `AuthFailed`。

内置 Vertex ADC 对凭据 URL 优先读取 `HTTPS_PROXY`，其次是 `HTTP_PROXY`，
也接受小写名称。`NO_PROXY` 匹配凭据 URL、origin、主机名或带点的域名后缀。
显式空的 `NO_PROXY` 表示绕过列表为空。只有未设置 `NO_PROXY` 时才读取
`no_proxy`。如果自定义 `AuthContext::env` 会过滤空值，可通过
`AuthContext::env_raw` 提供原始值。
选中代理后，HTTP 和 HTTPS 凭据 URL 均使用 CONNECT。对 HTTPS 凭据 URL，
客户端先校验隧道内的目标服务器再发送凭据。HTTPS 代理本身也在 CONNECT 前校验。
模型请求使用传入的模型客户端。[凭据传输配置](provider-auth.zh.md)

## 结束或取消聊天调用

- 在 Tokio 上调用 `Models::stream_simple` 会启动聊天并返回 `ChatCall`。
  可以一边读取增量一边显示，通过 `Done` 取最终消息，或用
  `call.result().await` 取同一次调用的结果。SDK 接受终态后即可交付两者，任务继续
  排空来源并收尾遥测。需要等待这些工作时，用 `call.result_after_cleanup().await`
  或迭代到公开 EOF。
- Chat Completions 可能先发送 `finish_reason`，再发送最后的用量或错误。
  使用完整结果前，等 SDK 发出 `Done`。失败时，`CallFailure::cause()`
  返回具体错误，`message()` 保留已生成的部分。成功时也可同时查看
  `AssistantMessage::raw_stop_reason` 和规范化的 `stop_reason`。
- OpenRouter Chat Completions 会在 `raw_stop_reason` 中同时记录不同的上游结束原因。
  如果 `stop` 带有上游故障原因，且回复没有可见文本或工具调用，SDK 会先结束
  已打开的内容块，再交付流错误。整次调用的重试分类器可在模型请求结束后识别该错误。
- 在发起调用前克隆请求的 `cancel` 令牌，需要停止时将其取消。持有
  `ChatCall` 时，可用 `abort().await` 等待任务退出。放弃读取或等待结果后，
  任务仍可能继续。在终态前取消时，SDK 返回 `Aborted` 和 `Cancelled` 错误。
  在终态后调用 `abort()` 会释放来源并返回已确定的结果。
- Anthropic、OpenAI Chat 和 Responses 以及 Azure Responses 可能在令牌取消时
  交付已完成 raw 回调的帧中的文本或推理。OpenAI Chat 还会在取消错误前结束
  打开的文本和推理块。请在 `Done` 后执行工具。
- 关闭会话时等待 `models.cleanup_session_resources(Some(session_id))`，清除该会话
  的严格工具限制记录，并释放该 `Models` 实例持有的对应 Codex 资源。传 `None`
  会清除全部限制记录（包括显式空 ID），并释放该实例持有的全部 Codex 会话资源。
  `Some("")` 返回 `EmptySessionId`，无清理效果。结果报告仍注册和已移除的供应商
  中确认完成的连接资源操作。
  清理会删除当时的严格工具记录。关闭会话前先取消并等待活跃请求结束。
  仍在途的请求若随后收到符合条件的拒绝，可以重新写入记录。

反复注册同一个 Faux 句柄会复用其清理命名空间。供应商替换或移除后，仍可调用的
路由、已捕获的调用以及待确认的清理仍保留对应资源。全集合清理确认释放后会移除
已经脱离路由和调用的命名空间。HTTP 连接池由共享的 `HttpClient` 持有，释放
最后一个客户端持有者后，相应的传输任务也会退出。

重试与诊断见[观察请求与处理失败](utilities.zh.md#观察请求与处理失败)。

## WebSocket Upgrade

Codex 可通过 `Request::transport` 选择 `TransportPreference::Sse`，只走
SSE。`Auto`、`Websocket` 和 `WebsocketCached` 可以复用同会话、账号和端点的
空闲 WebSocket。最近一次缓存交换与投影后的请求前缀一致，且其余请求字段相同
时，`Auto` 和 `WebsocketCached` 发送 `previous_response_id` 和新增输入。
`Websocket` 发送完整输入，在成功复用连接后保留原缓存前缀。单独的 SSE 调用也
保留该连接上的前缀。每个会话和账号保留一个空闲连接，每个 `Models` 资源命名空间
跨会话与账号最多保留 64 个。容量
不足时优先淘汰最早归还的连接。空闲满五分钟也会移除连接。移除时释放续接状态，
并开始有时限的 Close 交换。借用连接时还会检查 45 分钟总寿命。淘汰、到期或清理
后，下次选用 WebSocket 时重新连接并发送完整输入。显式清理会等待目标会话已经
开始的 Close 交换。

Codex 在标头转换和载荷回调前要求解析后的凭据使用 Bearer 且包含账号 ID。两种传输都在
转换后设置受管理标头。请求或转换结果包含此类标头时，本地返回错误。WebSocket
握手收到 401 或 403 时报告凭据撤销，429 报告限流，408 或 504 报告超时。
本地连接期限耗尽同样以超时结束。HTTP 426 等传输不匹配可回退到 SSE。

Codex 按连接接收顺序读取完整的 WebSocket 文本消息和二进制消息。Ping 可以穿插在
分片之间，数据消息重组后解码。文本要求合法 UTF-8，二进制中的无效 UTF-8 转为替换
字符。每条消息去掉一个开头的 UTF-8 BOM。解码后的空消息会跳过，空闲期限照常计算。
JSON 语法错误在当前消息处结束本次调用并发出流错误。

供应商声明消息项时，Codex 为该项分配公开文本位置。WebSocket 和 SSE 都把
交织的正文与拒绝增量归到对应位置。`TextEnd` 跟随各自的完成帧，成功终态会关闭
仍打开的文本块。最终助手消息和完整回放沿用消息项声明顺序，项内内容按供应商
给出的最终顺序交付。

API、供应商和请求模型相同时，Codex 会回放文本签名。保存文本块时一并保存签名
字符串。旧版项 ID 和 v1 结构化签名均可回放。v1 签名可带 `commentary` 或
`final_answer` 阶段。空 ID 或缺失 ID 按消息与文本块位置生成。超过 64 个 UTF-16
码元的 ID 通过确定性短哈希缩短。切换身份或旧记录缺少协议来源时，保留可见
文本，生成新 ID 并省去原阶段。续接比较投影后的请求项，仅改变签名编码时仍可能续接。

续接状态绑定到连接。交付内容块或工具事件前，
`previous_response_not_found` 允许换线一次并发送完整输入。某次尝试的首个普通
供应商事件前收到 `websocket_connection_limit_reached`，也允许换线一次。
两种额度独立。第二次续接拒绝直接结束。第二次在供应商事件前收到连接上限拒绝时
可以回退到 SSE。

SSE 在成功响应的头回调返回后发出 `Start`。WebSocket 在首个普通供应商事件的 raw
回调返回后发出 `Start`。一次调用在恢复期间最多发出一次 `Start`。首个供应商事件
之前的传输断开可回退到 SSE。流开始后的传输断开会返回部分内容和终态错误。有回退
记录时，同一会话后续请求走 SSE。每个命名空间最多保留 1,024 条记录和 1 MiB 的
UTF-8 会话键，按最近一次记下该故障的时间计五分钟。读取不会延长寿命，超过容量
时淘汰最早记录。等待定向或全局会话清理可立即删除对应记录。清理或到期后，
偏好 WebSocket 的请求可重新尝试升级。取消活动 WebSocket 会在有界的 Close
交换后释放连接。非零 `Request::timeout` 限制 WebSocket 等待下一条应用消息的时间。

SSE 发送冻结的完整载荷，默认无额外 POST。调用者显式设置重试额度后，成功响应头
之前的瞬时失败最多发出指定次数的额外 POST。`retry-after-ms` 优先于
`Retry-After`，等待上限适用于服务器提示。没有提示时从一秒开始逐次翻倍。
收到 429 后，会在有界读取中识别额度耗尽，并返回固定诊断。
`on_payload` 每次通过前置校验的逻辑调用只运行一次，`on_response` 对收到的每个 SSE HTTP 响应头
运行一次。选择 WebSocket 系列传输时，在同次调用内使用 SSE 额度。显式选择 SSE
时，准备式入口向调用者交付重试许可。取消会中断退避，并释放等待响应头或正文的
请求。

两种传输都将非空的初始系统提示放入 `input`。启用原生工具变更时，初始
`additional_tools` 项排在提示之前。模型兼容选项决定提示的角色为 `developer`
或 `system`。两个会话亲和请求头使用显式会话 ID。模型支持输出上限时，正数
`max_tokens` 会成为 `max_output_tokens`，最小值为 16。

自行接入传输时，可启用 `websocket-compression`，使用公开的
`opi_ai::ws::upgrade` 完成升级。普通 `Models` 调用由 adapter 选择传输方式。

## Deferred Transport 语义

通过 `Models::register_deferred_api` 接入后端后，`submit_deferred` 可能返回
`StopReason::Deferred`。应用可保存 `message.deferred` 中的 `DeferredHandle`，
以便稍后恢复。handle 标识供应商、模型和 API。重启应用后要接回匹配的后端。

| 应用需要 | API | 返回时机 |
| --- | --- | --- |
| 查询一次并取得结果 | `fetch_deferred(&handle, call).await` | 首次轮询启动查询，首个终态确定后即可返回。 |
| 读取单次查询的流事件 | `stream_deferred(&handle, call)` | 在 Tokio 上立即调度查询并返回 `ChatCall`。终态结束公开迭代，`result()` 可在响应源仍打开时返回。 |
| 查询一次并等待本地清理 | `stream_deferred(&handle, call).result_after_cleanup().await` | 等待响应源释放及轮询遥测收尾。 |
| 请求取消远端任务 | `cancel_deferred(&handle, cancel_call).await` | 单独向远端发起尽力取消。 |

`DeferredFetchCall` 默认 `wait_ms: 0`，只查一次状态。正值指定由后端解释的
长轮询等待预算。任务仍在等待时，查询结果也为 `Deferred`。使用返回的 handle
和 `poll_after_ms` 提示安排下次查询。需要在本地拒绝已过期的 handle 时，通过
`now_ms` 传入 Unix 毫秒时间。发起查询前，可用 `Models::validate_deferred_handle`
校验路由和有效期。未传入时间时，由后端处理过期。

丢弃 `ChatCall` 或已轮询的结果 future 后，后台任务会继续排空响应源，并在释放后
收尾轮询遥测。需要停止本地查询或排空时，取消 `DeferredFetchCall::cancel` 令牌。
终态前取消会返回类型化的 `Cancelled` 错误和带 `Aborted` 的消息。终态后取消会
保留已确定的结果。本地取消后可以用同一个 handle 重新查询。用 `cancel_deferred`
请求后端取消远端任务，之后再查询会向后端取得任务状态。
