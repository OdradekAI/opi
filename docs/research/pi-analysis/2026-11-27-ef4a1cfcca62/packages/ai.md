# ai · 模型操作、数据归属与分类协议

固定源码 `ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe`，包版本 1.6.1。文中行号从 1 开始，以 Pi 源码根为准。

`packages/ai/src/index.ts:1–49` 是无注册副作用的公共核心；独立 provider 工厂和 API 适配器在子路径，旧全局注册路径位于 compat。包 manifest 单列有副作用的兼容及图像模块。生产 API 依赖上游 SDK、pi-schema、pi-telemetry 及传输辅助库。宿主用 createModels 装配实例，chat、image、classifier 有不同的请求与终止表示。不能把模型目录中出现一个 ID 当成当前账号有权使用它。

## 请求和流

`packages/ai/src/models.ts:884–978` 每次请求解析 provider 认证；账号给出的 baseUrl 可替换名义端点，显式请求 key 和 headers 逐项覆盖，transformHeaders 在合并后运行。stream/streamSimple 先规范化 transcript，交给 lazyStream 取得 provider 流；complete 是对相应流取 result()。`src/utils/transcript.ts:10–33,245–263` 将外层 prompt/工具压入 timestamp=0 的首条 system，均空时复用传入消息数组。工具不支持原位更新时传当前集合，全量支持变化时顶层列表为空，仅支持增加时折叠到最近一次删除/重定义为止。

`src/utils/event-stream.ts:25–89,97–129` 的队列由多个消费者共享，push 向一个等待者或 FIFO 交付；终止事件先兑现独立的最终结果并仍交给事件消费者，后续 push 被忽略。end 无结果时只唤醒遍历等待者。AssistantMessageEventStream 使用单调时钟补 durationMs，跳过已带耗时及时间戳早于本流的回放消息。这是可切实影响 UI 和账单显示的区别。

## 1.6.1 分类器

Codemode 在 `packages/coding-agent/src/extensions/codemode/execute.ts:832–834` 传入 signal 调用 Models.classify。`packages/ai/src/models.ts:1039–1055` 检查模型类型/输入、取得 provider、应用鉴权，失败折为分类结果。Radius 的 getModels 仅选聊天模型，getAllModels 含分类器。默认网关先使用内置目录，刷新后的账号目录整体接管列表，包括合法空列表；非默认网关从空列表开始，见 `src/providers/radius.ts:26–99`。Copilot 调用分类器时在账号端点后附 /v1，OAuth 的可见列表对聊天和分类分别过滤；缺少相应列表时不执行该过滤。见 `src/providers/github-copilot.ts:15–73`。

| 观察点 | pi-decision / Radius | openai-decisions / 包括 Copilot |
|---|---|---|
| 请求 | POST /decision，state 与按名组织的 questions 保留对象，images 非空才出现，sessionId 只在给出时传递 | POST /decisions，state 编成 JSON 文本，有图时改为含 data URL 的 user 内容；最多 128 个图片，bool 转 predicate |
| 回包 | 按请求问题取答案；choice 必须是已有选项，概率和置信度在 [0,1]，score 按等级个数验范围；额外问题忽略 | 数组按 name 建 Map，重复名称最后者生效；refusal 令整批报错，数值以有限数判定 |
| 部分成功 | 先记非空 responseId 和合法 usage，再解析答案；某题失败后清空 answers，保留前两者 | 先记 usage，再解析答案；本适配器没有读取 responseId 的步骤，504 跳过重试 |

两条链分别见 `src/api/pi-decision.ts:49–190`、`src/api/openai-decisions.ts:43–195`。共用 HTTP 发送器先调用一次 onPayload；每次尝试创建独立 timeout，先把 HTTP 状态交付 onResponse，再读错误或 JSON 正文，默认 maxRetries=2。Pi 结果的 aborted 判定看调用者 signal；单次 timeout 另成超时错误。见 `src/api/classifier-shared.ts:63–106`。1.6.1 release notes 将 responseId 作为分类器结果的可选能力；不能据此假定每条协议都填写它。

## 复刻与未决

`ai.classifier.pi-decision` 固定“已返回计费和 ID、答案非法”的反例；`ai.classifier.openai-decision` 固定协议映射与 504 的尝试次数。两条用假 fetch，可记录请求和结果，无需在线模型。工具参数严校验与强转由 schema 包说明。其余聊天/图像 adapter 的逐个字段、OAuth 刷新并发、模型数据生成与各端点的流终止条件仍须分别核对；已读协议之间也不能互相继承这些结论。

`src/api/lazy.ts:66–120` 调用 lazyStream 时立即启动 setup。setup 拒绝时将错误变成终止事件及最终消息；转发时先 push 再通知观察者。调用者的 signal 参与区分 aborted/error。另一个清理边界在 `src/session-resources.ts:1–24`，会尝试已登记的所有清理器后聚合多个失败。


## 适配器与构建输入

五种聊天 API 的严格工具、历史回放、终止事件与计费取值详见 [适配器专题](../units/ai-adapters.md)。模型 TS 生成器的 43 个 provider wrapper 与聚合出口分别与独立重建的字节比对，使用的输入和摘要见 [生成物证据](../evidence/generated-catalog.json)。
