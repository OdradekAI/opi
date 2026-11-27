# 模型 SDK 与遥测 SDK 要对齐哪些入口和输出

Type: grilling

Label: wayfinder:grilling

Status: resolved

Owner: Luiz / Codex

Blocked by: [独立接入与完整复刻如何分别验收](02-acceptance-scope.md) · [三份上游包的第三方依赖分别决定哪些可观察行为](03-dependency-behavior.md)

## Question

以公开操作、错误阶段、回调时点和输出字段为单位，如何把 Pi 1.6.1 映射到 opi-ai、opi-telemetry，哪些差异影响 Agent 的首次验收，哪些属于完整 SDK 验收？

AI 至少覆盖模型的发现与注册、聊天流/工具/分类/图像/deferred、认证、恢复与清理。优先用先返回 503、再返回 200 的受控端点测 onResponse，用含缓存的分类响应核对分类器用量和 responseId。Telemetry 对照 span/metrics、carrier/links、存储查询、文本渲染及第三方 adapter 测试入口。较旧的 opi telemetry 观察故障策略有自己的调用者，须逐例保留或更改。

[crates/opi-ai/src/api/openai_decisions.rs:299](../../../../crates/opi-ai/src/api/openai_decisions.rs#L299) · [crates/opi-ai/src/classifier.rs:85](../../../../crates/opi-ai/src/classifier.rs#L85) · [crates/opi-ai/src/types/classifier.rs:337](../../../../crates/opi-ai/src/types/classifier.rs#L337) · [crates/opi-telemetry/src/lib.rs](../../../../crates/opi-telemetry/src/lib.rs) · [Pi packages/ai/src/api/classifier-shared.ts:119](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/api/classifier-shared.ts#L119) · [Pi packages/telemetry/src/index.ts:12](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/telemetry/src/index.ts#L12) · [Pi packages/telemetry/src/render.ts:28](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/telemetry/src/render.ts#L28)

### 首批可复现的对照

| 观察面 | 同一输入与两边的静态预期 |
|---|---|
| 分类器用量 | 输入 2,000，其中 cached_tokens 为 1,600、cache_write_tokens 为 100。Pi 给普通输入记 300；opi 当前解析器读取父级 input_tokens。总用量即便相同，分类和费用仍可不同。 [Pi 测试](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/test/openai-decisions.test.ts#L142) · [Rust 解析](../../../../crates/opi-ai/src/classifier.rs#L85) |
| HTTP 观察者 | OpenAI 风格分类器遇到可重试 503 再取得 200。给两端相同重试策略和响应体，分别记录每次状态和回调相对读 body 的先后。Pi 在取响应后、读 body 前通知，opi 这条路线到成功解析后才通知。 [Pi 发送器](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/api/classifier-shared.ts#L88) · [Rust adapter](../../../../crates/opi-ai/src/api/openai_decisions.rs#L299) |
| 空与失败的结果 | pi-decision 的成功 HTTP 响应如果携带 responseId 和 usage、随后答案解析失败，已读到的字段仍可观察。Rust ClassifierResult 已能表达失败时保留 usage，当前公开类型还缺 responseId。 [Pi 实现](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/api/pi-decision.ts#L179) · [Rust 结果](../../../../crates/opi-ai/src/types/classifier.rs#L337) |
| Telemetry | 让应用把同一 span 的 carrier 注入后交给另一个上下文，再关联、查询并渲染已结束的记录。已有重合面包括显式上下文、内存记录，以及 counter、upDownCounter 和 histogram 三种指标。 [Pi 指标接口](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/telemetry/src/metrics.ts#L37) · [Rust 指标](../../../../crates/opi-telemetry/src/metrics.rs#L45) |

以上为源码和既有断言给出的预测。新目标版本的双端运行结果另行记录。

### SDK 验收范围与证据

建议按入口及调用者验收。Agent 主循环实际调用流接口和工具参数校验。仓外接入用例覆盖它走到的请求、逐步事件、错误、取消，以及配置遥测时可观察到的记录。独立分类、图像生成、延迟结果的轮询或恢复，以及遥测传播、查询、渲染等公开入口，各自在完整 SDK 验收中给出可复跑的用例。若某条 Agent 路径也调用其中的能力，该路径使用的契约同时进入第一道验收。[Pi Agent 流入口](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/agent/src/types.ts#L20) · [Pi Agent 工具校验](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/agent/src/agent-loop.ts#L736)

AI 的字段、回调次数和发生阶段以相应 Pi 入口为目标。以分类请求为例，端点先返回可重试的 503、再返回 200，调用者应看到两个响应，并可在响应体解析前读取状态。Telemetry 的完整验收覆盖适配器契约、空实现、内存实现和第三方适配器可复用的一致性用例。OpenTelemetry、Sentry 的配置与导出归宿主。SQLite 存储实现在上游 Chord，通用查询及其内存实现属于 Telemetry。[Pi 分类回调](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/api/classifier-shared.ts#L92) · [Pi 存储契约](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/telemetry/README.md#L289)

## Answer

维护者于 2026-11-27 确认两项规则。

1. AI 公开回调按对应 Pi 1.6.1 入口的次数、顺序与发生阶段验收。对分类请求，固定一次可重试的 503 和随后一次 200，断言 `onResponse` 依次收到两个状态，并在各自响应体被读取前完成。另用已收到响应头、正文读取失败的样本验证回调仍可见。[Pi 分类请求](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/api/classifier-shared.ts#L92) · [Rust 分类请求](../../../../crates/opi-ai/src/api/openai_decisions.rs#L404)
2. 直接调用遥测接口时，调用者能收到适配器错误。AI 自动记录请求时，记录失败应产生诊断，模型成功值或原始模型错误照常交付。分别对“直接调用失败”“模型成功且遥测失败”“模型失败且遥测失败”取证，和固定版本的 Pi 分开记录结果。[Rust 遥测故障断言](../../../../crates/opi-telemetry/tests/failures.rs#L90) · [Rust AI 请求观察者](../../../../crates/opi-ai/src/telemetry.rs#L438) · [Rust 业务结果回归](../../../../crates/opi-ai/examples/lifecycle_differential.rs#L2606)

以上是已确定的实施与验收目标。双端运行结果仍待实施阶段补齐。
