# Pi 1.6.1 的五个聊天 API 适配器

源码为 `ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe`，下文文件和行号均相对该提交的 `packages/ai/`。范围包括 `openai-responses`、`openai-completions`、`anthropic-messages`、`google-generative-ai` 和 `google-vertex`。下述行为根据固定源码与同版测试静态核过。Azure 的一个测试直接检查共享的 Responses 回放函数，Codex 的一个测试检查同一函数的工具回放。这两项证据的适用范围限于共享转换。

## 一份工具声明如何变成请求

**事实。** `constrainedSampling: {type:"json_schema", strict:"prefer"|"require"}` 会先检查能力与 schema。支持时克隆参数，要求对象的所有属性，原先可选的非空值属性加上 null 的分支，关闭额外属性。转换不了或模型不支持时，prefer 可以回退，require 会在本地报带工具名的错误。grammar 是另一条分支。OpenAI grammar 能力开启时选第一个可用的 Lark、regex 变体，工具需有且仅有一个必需字符串属性；没有可用变体会报错。对应 `src/api/constrained-sampling.ts:56–145,228–309`，`test/constrained-sampling.test.ts:92–155`。

| API | 普通函数与严格工具的实际请求 | 可观察的反例 |
|---|---|---|
| OpenAI Responses | 普通字段与 strict 位于 `{type:"function",name,parameters,strict}`。启用 grammar 后用 `{type:"custom",name,format:{type:"grammar",syntax,definition}}`。 | 支持 strict 的普通工具默认显式 false，禁用支持时省略此键。见 `src/api/openai-responses-shared.ts:481–517`、`src/api/openai-responses.ts:344–354`。 |
| Chat Completions | 普通工具是 `{type:"function",function:{name,parameters,strict}}`，grammar 的格式和语法嵌在 `custom.format.grammar`。 | 支持 strict 时的默认、禁用和 require 规则与上一行共用解析器，两种 HTTP body 的 JSON 层级不同。见 `src/api/openai-completions.ts:1498–1532`。 |
| Anthropic Messages | `{name,description,input_schema}` 仅在严格模式实际开启时加入 `strict:true`。非严格 schema 从根对象取 properties、required 以及支持的定义等字段。 | 精确命中的 HTTP 拒绝可触发第二次请求，仅把 prefer 降回普通 schema。即使两工具同处一请求，require 在第二次仍为 true。见 `src/api/anthropic-messages.ts:777–829,1775–1826`。 |
| Gemini 和 Vertex | 两个 buildParams 均传 `convertTools(currentTools,false,supportsStrictMode)`，声明用 `functionDeclarations[].parametersJsonSchema`。决定严格性的是请求级 `functionCallingConfig.mode`。 | Gemini 主版本 ≥3（支持有前缀的 ID）默认支持，compat 可覆盖。至少一个可严格工具，默认或 auto 得 VALIDATED。显式 any/none 得 ANY/NONE。require 的能力校验发生在选择 any/none 之前。见 `src/api/google-shared.ts:491–549`、`src/api/google-generative-ai.ts:395–413`、`src/api/google-vertex.ts:505–523`，及 `test/google-shared-convert-tools.test.ts:237–273`。 |

**Anthropic 请求重试的界线。** 降级要求仍有 prefer 工具、此前尚未降级、调用未取消，且发送请求时抛出 SDK 的 HTTP 400 `invalid_request_error`，消息中出现三种已知限制文本之一。第一响应已建立后收到 SSE error、onPayload 抛异常、第二次仍遭拒都各自结束。会话 s 首次拒绝，从 `[true,true]` 到 `[省略,true]`，同会话下次直接使用后一份；无 session 的下次请求重新尝试 true。诊断只在发生降级时写入。按 session 的集合与 Bedrock 共用，资源清理可释放记忆，超过 10,000 个 ID 时移除最早插入者。见 `src/api/strict-tool-limits.ts:7–51`、`src/api/anthropic-messages.ts:777–829`、`test/anthropic-strict-tool-fallback.test.ts:195–306`。

## 哪些历史内容能再发给模型

**事实。** 共享前置转换同时比较源消息的 provider、api、model ID。任一不同就略过 thinking，去掉可见文本的签名和工具签名；有 ID 规范化函数时，还要把新 ID 写回相应 toolResult。同模型允许回放有签名的空思考或 redacted 内容，最终 wire 表示由下游决定。Google 转换器内有“外来思考变文字”的局部分支；逐级跟踪可见，普通入口先经过共享转换，外来思考已被删除。见 `src/api/transform-messages.ts:91–165`、`src/api/google-shared.ts:245–254,284–318`、`test/transform-messages-cross-model-thinking.test.ts:40–96`。

| API | 下一请求可见的历史 | 对照用例 |
|---|---|---|
| Responses | `output_item.done` 把 reasoning item 整体存入 thinkingSignature；同模型回放时解析 JSON 成原 item。终态按 reasoning ID 补回仅在 terminal 才出现的 encrypted_content，优先保留 done 中已有值。函数调用保留 `call_id\|itemId` 的两部分，类型匹配时保留项 ID，重放标记 completed。与原模型同 provider/API 但不同 ID 时省略 item ID，工具结果只用 call_id。 | Azure fake 流以同一 rs ID 分别在 done/terminal 放两个不同密文，再让 done 缺失密文。另一个共享转换测试对比 fc_ 和 ctc_。见 `src/api/openai-responses-shared.ts:360–439,452–467,648–671,789–806`、`test/azure-openai-responses-reasoning-replay.test.ts:83–135`、`test/openai-responses-tool-call-replay.test.ts:30–73`。 |
| Completions | 原始 reasoning_content/reasoning/reasoning_text 取首个非空，同帧先发思考再发文本。结构化 reasoning_details 保存在 thinkingSignature，后续请求还原数组；老档只有 toolCall.thoughtSignature 中的 encrypted detail 也可恢复。requiresThinkingAsText 启用时同模型可见思考以文本加入 content。 | `test/openai-completions-reasoning-details.test.ts:118–159,263–277`。转换与流解析见 `src/api/openai-completions.ts:595–655,1326–1365,1398–1400`。 |
| Anthropic | redacted 回复存为 `redacted_thinking.data`；签名存在的空 thinking 仍发。非空 thinking 若缺有效签名，默认转 text；启用 allowEmptySignature 后发 thinking 和空字符串 signature。 | `test/anthropic-empty-thinking-signature-compat.test.ts:82–98`，`src/api/anthropic-messages.ts:1584–1635`。 |
| Gemini 和 Vertex | 同来源并满足 base64 形状与长度检查的签名可随 text、thought、functionCall 回放；合法签名所附空块保留。缺签名的调用原样编码。Gemini 3+、claude- 及 gpt-oss- 模型给 functionCall 和 functionResponse 带 id。 | 两个适配器均有无签名调用用例；另有空文本与空思考的签名测试。见 `src/api/google-shared.ts:194–231,287–330,364–383`、`test/google-shared-gemini3-unsigned-tool-call.test.ts:100–139` 和 `test/google-shared-signed-empty-blocks.test.ts:59–106`。 |

## 流在何时完成

- **Responses。** 按 output_index 找工具，参数 delta 只更新对应项的输入；`output_item.done` 才从未完成集合中删除该项。含工具、终态映射为 stop 时提升至 toolUse；若此时仍有未闭合项，整体 error。通用 EOF 缺少终态也报错。收到 incomplete 则保留 `incomplete.<reason>`，max_output_tokens 得 length，content_filter 或未知 reason 得 error。failed 会优先保留 provider code/message。见 `src/api/openai-responses-shared.ts:699–719,770–869,933–953` 与 `test/openai-responses-terminal-event.test.ts:244–279,396–447`。
- **Completions。** 按 index 优先、ID 次之匹配工具 delta，EOF 后按块结束并检查 finish_reason。缺 finish_reason 默认 error；兼容模型关闭要求后可以从内容推导 stop/toolUse。`content_filter` 的 rawStopReason 和错误文字均保留。见 `src/api/openai-completions.ts:434–476,498–553,692–733,1584–1607`，`test/openai-completions-tool-choice.test.ts:707–751`。
- **Anthropic。** `message_delta.stop_reason` 决定终态。end_turn 得 stop、tool_use 得 toolUse、max_tokens 得 length、refusal 得 error，并优先使用 stop_details.explanation；若始终 pending，返回缺 stop reason 的 error。收到初始 message_start 后断流仍可保留 id 与已计费用量。见 `src/api/anthropic-messages.ts:838–863,974–985,1028–1059,1830–1855`。
- **Gemini 和 Vertex。** 一个完整 functionCall part 就产生 start→单个 delta（参数 JSON）→end。重复或缺失的 ID 重新生成。STOP 携带调用映射 toolUse，MAX_TOKENS 与 CONTINUATION 均为 length；这两个构造器把 SDK 的 automaticContinuation 设为 false。若无 finishReason，则在已记录的 promptFeedback 与“收到 N 个 chunk”之间择一报告；空流和 prompt blocked 在重试判断上也不同。两个适配器均会把已观察到的 AbortSignal 映射为 aborted；流挂掉且未取消则按 error 收尾。见 `src/api/google-generative-ai.ts:100–124,185–260,282–306,395–413`、`src/api/google-vertex.ts:116–140,201–275,297–321,505–523`，`test/google-stream-errors.test.ts:63–80`、`test/google-stop-reason-continuation.test.ts:30–61`。

## 同一份 Usage 如何定价

| API | 输入和输出的单位 | totalTokens 与价格 |
|---|---|---|
| Responses | 输入为 max(0,input_tokens−cached_tokens−cache_write_tokens)。output_tokens 已含 reasoning，reasoning 单列。 | 取 provider total_tokens，缺失记 0。openai-responses 先按 catalog 计价，再按 service tier 放大所有成本项，flex ×0.5、priority/fast ×2（模型 ID 恰为 gpt-5.5 时 ×2.5）。见 `src/api/openai-responses-shared.ts:666–698`、`src/api/openai-responses.ts:417–444`。 |
| Completions | 先试 chunk.usage，再试首个 choice.usage。缓存读字段优先详情，再 prompt_cache_hit_tokens，再顶层 cached_tokens。completion_tokens 已含 reasoning。 | 自算 input + output + cacheRead + cacheWrite。测试文件 `test/total-tokens.test.ts:8–12` 的前言对此处称用 native total_tokens；实现与专门的 mock 用例支持自算。见 `src/api/openai-completions.ts:555–576,1535–1581`、`test/openai-completions-tool-choice.test.ts:1556–1588,1591–1629`。 |
| Anthropic | message_start 建 usage；message_delta 仅以非 null 的输入/输出/cache 值覆写。reasoning 是 output 的子集。cacheWrite1h 是 cacheWrite 的子集。 | 自算组件之和，1h 写入用 2×输入费率，其余按普通缓存写费率。固定测试中 60 万 5m 加 40 万 1h 的缓存写费用为 7.75，单次 100 万无 TTL 细分为 6.25。见 `src/api/anthropic-messages.ts:840–863,985–1024`，`test/anthropic-cache-write-1h-cost.test.ts:62–75,112–123`。 |
| Gemini 和 Vertex | input = promptTokenCount − cachedContentTokenCount，源码不对负值取零。output = candidatesTokenCount + thoughtsTokenCount，另存 reasoning 和 cacheRead，cacheWrite 为零。 | 直接取 totalTokenCount，缺失记零。若 mock 的 prompt=20、cache=7、candidates=5、thoughts=3、total=29，内部金额按 13 输入、7 缓存读、8 输出计算，内部 totalTokens 仍是 29。见 `src/api/google-generative-ai.ts:242–260` 与 `src/api/google-vertex.ts:257–275`。 |

**事实。** `calculateCost` 以输入加缓存读写计阶梯，选严格超过门槛的最高档，以每百万 token 费率分项估算，设置 totalFromProvider=false。OpenRouter 的 Chat 与 Anthropic 路径另允许覆盖总额。非自带密钥可接受 0；自带密钥时要有有效平台价与 upstream 成本。字段不完整保留目录估价。供应方报告的总额可能与四项本地估价之和不同。见 `src/models.ts:1289–1309`、`src/utils/openrouter-cost.ts:20–55`、`src/api/openai-completions.ts:1574–1581`、`src/api/anthropic-messages.ts:1013–1025` 及 `test/openrouter-cost.test.ts:25–76`。

## Rust 验证建议与证据界线

**方案。** 用同一内部 transcript 产生五个适配器的结构化请求快照；对流保存 provider 原事件、外部事件、最终 AssistantMessage；分别比对 rawStopReason、内部 stopReason、块索引、原始签名与费用来源。生成 ID、时间或计数按出现顺序归一，密文用固定测试字符串精确比对。能力开关、被拒的首个 HTTP 请求、已建立响应后的异常都应作为独立输入。按固定源码将人工不一致的 total 注入模拟流，可以直接查出错误复用的计价算法。

本节给出的数值、序列和失败结论来自代码追踪和上游测试断言。无凭证、无网络调用，未运行上游测试；重复 Google call ID 与人工矛盾 usage 两例是按源码构造的差分向量。此专题不覆盖全部代理兼容标志、真实账单、传输重连或所有供应商 API。
