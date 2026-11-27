# 行为契约

固定版本 `ef4a1cfcca62`。每项从入口追到具体源码；证据标注 commit 行号。右侧案例记录如何观察相同输入下的事件、输出或状态。以下为已证实的子集。

## agent.proxy.eof

代理流逐个处理 LF 分隔的 data 行；尾帧可省略 LF，缺少 done/error 的 EOF 会返回 error 消息。

实现与测试定位：[`packages/agent/src/proxy.ts:175`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/agent/src/proxy.ts#L175) · [`packages/agent/test/proxy.test.ts:78`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/agent/test/proxy.test.ts#L78)。 [差分案例](conformance.md#caseagentproxyeof)

## agent.run.settlement

Agent 更新状态后按注册顺序等待各监听器。agent_end 监听器未完成时，实例仍忙，waitForIdle 尚未兑现。

实现与测试定位：[`packages/agent/src/agent.ts:517`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/agent/src/agent.ts#L517) · [`packages/agent/src/agent.ts:560`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/agent/src/agent.ts#L560) · [`packages/agent/test/agent.test.ts:400`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/agent/test/agent.test.ts#L400)。 [差分案例](conformance.md#caseagentrunsettlement)

## agent.tools.hook-arguments

Agent 的 beforeToolCall 可以原地改已验证参数，随后直接交 execute。

实现与测试定位：[`packages/agent/src/agent-loop.ts:690`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/agent/src/agent-loop.ts#L690) · [`packages/agent/test/agent-loop.test.ts:581`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/agent/test/agent-loop.test.ts#L581)。 [差分案例](conformance.md#caseagenttoolshook-arguments)

## agent.tools.order

默认并行批依模型顺序预处理，立即拒绝的项会在预处理阶段先发 end；放行的工具按完成先后发 end，结果消息依调用顺序追加。

实现与测试定位：[`packages/agent/src/agent-loop.ts:592`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/agent/src/agent-loop.ts#L592) · [`packages/agent/src/agent-loop.ts:518`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/agent/src/agent-loop.ts#L518) · [`packages/agent/test/agent-loop.test.ts:790`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/agent/test/agent-loop.test.ts#L790)。 [差分案例](conformance.md#caseagenttoolsorder)

## agent.tools.truncated

length 截断使本轮每个工具调用产生错误结果，所有执行回调跳过，允许模型再发起请求。

实现与测试定位：[`packages/agent/src/agent-loop.ts:267`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/agent/src/agent-loop.ts#L267) · [`packages/agent/src/agent-loop.ts:488`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/agent/src/agent-loop.ts#L488) · [`packages/agent/test/agent-loop.test.ts:509`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/agent/test/agent-loop.test.ts#L509)。 [差分案例](conformance.md#caseagenttoolstruncated)

## ai.adapters.anthropic-prefer

Anthropic 指定 HTTP 400 可降级 prefer 一次，require 保持严格，记忆跟随 session。

实现与测试定位：[`packages/ai/src/api/anthropic-messages.ts:777`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/api/anthropic-messages.ts#L777) · [`packages/ai/src/api/anthropic-messages.ts:1775`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/api/anthropic-messages.ts#L1775) · [`packages/ai/src/api/strict-tool-limits.ts:7`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/api/strict-tool-limits.ts#L7) · [`packages/ai/test/anthropic-strict-tool-fallback.test.ts:228`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/test/anthropic-strict-tool-fallback.test.ts#L228)。 [差分案例](conformance.md#caseaiadaptersanthropic-prefer)

## ai.adapters.anthropic-replay

Anthropic 同模型历史的空签名行为由 allowEmptySignature 控制，已有签名可托住空内容。

实现与测试定位：[`packages/ai/src/api/anthropic-messages.ts:1594`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/api/anthropic-messages.ts#L1594) · [`packages/ai/src/api/transform-messages.ts:119`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/api/transform-messages.ts#L119) · [`packages/ai/test/anthropic-empty-thinking-signature-compat.test.ts:82`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/test/anthropic-empty-thinking-signature-compat.test.ts#L82) · [`packages/ai/test/transform-messages-cross-model-thinking.test.ts:40`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/test/transform-messages-cross-model-thinking.test.ts#L40)。 [差分案例](conformance.md#caseaiadaptersanthropic-replay)

## ai.adapters.billed-total

OpenRouter 兼容的 Chat/Anthropic 所报总价可与本地各项估价之和不同。

实现与测试定位：[`packages/ai/src/utils/openrouter-cost.ts:20`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/utils/openrouter-cost.ts#L20) · [`packages/ai/src/api/anthropic-messages.ts:1013`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/api/anthropic-messages.ts#L1013) · [`packages/ai/src/api/openai-completions.ts:1574`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/api/openai-completions.ts#L1574) · [`packages/ai/test/openrouter-cost.test.ts:25`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/test/openrouter-cost.test.ts#L25)。 [差分案例](conformance.md#caseaiadaptersbilled-total)

## ai.adapters.chat-eof

Chat Completions 对缺 finish_reason 的流有显式兼容开关。

实现与测试定位：[`packages/ai/src/api/openai-completions.ts:692`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/api/openai-completions.ts#L692) · [`packages/ai/src/api/openai-completions.ts:1584`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/api/openai-completions.ts#L1584) · [`packages/ai/test/openai-completions-tool-choice.test.ts:707`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/test/openai-completions-tool-choice.test.ts#L707) · [`packages/ai/test/openai-completions-raw-stop-reason.test.ts:72`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/test/openai-completions-raw-stop-reason.test.ts#L72)。 [差分案例](conformance.md#caseaiadapterschat-eof)

## ai.adapters.chat-history

Chat Completions 结构化 reasoning_details 既从当前 thinkingSignature 又能从旧档工具签名恢复。

实现与测试定位：[`packages/ai/src/api/openai-completions.ts:595`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/api/openai-completions.ts#L595) · [`packages/ai/src/api/openai-completions.ts:1326`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/api/openai-completions.ts#L1326) · [`packages/ai/src/api/openai-completions.ts:1398`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/api/openai-completions.ts#L1398) · [`packages/ai/test/openai-completions-reasoning-details.test.ts:118`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/test/openai-completions-reasoning-details.test.ts#L118)。 [差分案例](conformance.md#caseaiadapterschat-history)

## ai.adapters.google-eof

Google/Vertex 的断流、提示被拦截、CONTINUATION 与 signal 取消有不同终态。

实现与测试定位：[`packages/ai/src/api/google-generative-ai.ts:282`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/api/google-generative-ai.ts#L282) · [`packages/ai/src/api/google-vertex.ts:297`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/api/google-vertex.ts#L297) · [`packages/ai/src/api/google-shared.ts:570`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/api/google-shared.ts#L570) · [`packages/ai/src/api/google-generative-ai.ts:395`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/api/google-generative-ai.ts#L395) · [`packages/ai/src/api/google-vertex.ts:505`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/api/google-vertex.ts#L505) · [`packages/ai/test/google-stream-errors.test.ts:63`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/test/google-stream-errors.test.ts#L63) · [`packages/ai/test/google-stop-reason-continuation.test.ts:35`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/test/google-stop-reason-continuation.test.ts#L35)。 [差分案例](conformance.md#caseaiadaptersgoogle-eof)

## ai.adapters.google-mode

Gemini 与 Vertex strict 通过整请求 functionCallingConfig.mode 发出。

实现与测试定位：[`packages/ai/src/api/google-shared.ts:491`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/api/google-shared.ts#L491) · [`packages/ai/src/api/google-generative-ai.ts:395`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/api/google-generative-ai.ts#L395) · [`packages/ai/src/api/google-vertex.ts:505`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/api/google-vertex.ts#L505) · [`packages/ai/test/google-shared-convert-tools.test.ts:237`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/test/google-shared-convert-tools.test.ts#L237)。 [差分案例](conformance.md#caseaiadaptersgoogle-mode)

## ai.adapters.google-replay

Google 两适配器仅回送本模型有效的 base64 签名，支持签名承载的空块。

实现与测试定位：[`packages/ai/src/api/google-shared.ts:194`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/api/google-shared.ts#L194) · [`packages/ai/src/api/google-shared.ts:284`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/api/google-shared.ts#L284) · [`packages/ai/src/api/transform-messages.ts:119`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/api/transform-messages.ts#L119) · [`packages/ai/test/google-shared-gemini3-unsigned-tool-call.test.ts:100`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/test/google-shared-gemini3-unsigned-tool-call.test.ts#L100) · [`packages/ai/test/google-shared-signed-empty-blocks.test.ts:59`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/test/google-shared-signed-empty-blocks.test.ts#L59)。 [差分案例](conformance.md#caseaiadaptersgoogle-replay)

## ai.adapters.google-tool-parts

Google 逐个完整 functionCall part 产生 start/delta/end，重复 ID 需要以本地唯一值替换。

实现与测试定位：[`packages/ai/src/api/google-generative-ai.ts:185`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/api/google-generative-ai.ts#L185) · [`packages/ai/src/api/google-vertex.ts:201`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/api/google-vertex.ts#L201)。 [差分案例](conformance.md#caseaiadaptersgoogle-tool-parts)

## ai.adapters.responses-replay

Responses 重放函数与自定义工具的两段 ID，并用终态的加密项补齐同 ID 思考。

实现与测试定位：[`packages/ai/src/api/openai-responses-shared.ts:360`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/api/openai-responses-shared.ts#L360) · [`packages/ai/src/api/openai-responses-shared.ts:648`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/api/openai-responses-shared.ts#L648) · [`packages/ai/src/api/openai-responses-shared.ts:789`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/api/openai-responses-shared.ts#L789) · [`packages/ai/test/azure-openai-responses-reasoning-replay.test.ts:83`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/test/azure-openai-responses-reasoning-replay.test.ts#L83) · [`packages/ai/test/openai-responses-tool-call-replay.test.ts:30`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/test/openai-responses-tool-call-replay.test.ts#L30)。 [差分案例](conformance.md#caseaiadaptersresponses-replay)

## ai.adapters.responses-terminal

Responses 要求终止事件；返回 toolUse 还要求输出项逐一闭合。

实现与测试定位：[`packages/ai/src/api/openai-responses-shared.ts:817`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/api/openai-responses-shared.ts#L817) · [`packages/ai/src/api/openai-responses-shared.ts:933`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/api/openai-responses-shared.ts#L933) · [`packages/ai/src/api/openai-responses.ts:228`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/api/openai-responses.ts#L228) · [`packages/ai/test/openai-responses-terminal-event.test.ts:244`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/test/openai-responses-terminal-event.test.ts#L244) · [`packages/ai/test/openai-responses-terminal-event.test.ts:396`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/test/openai-responses-terminal-event.test.ts#L396)。 [差分案例](conformance.md#caseaiadaptersresponses-terminal)

## ai.adapters.usage-anthropic

Anthropic 分开记录两种缓存写入时长并计算费用，增量只覆写有值的字段。

实现与测试定位：[`packages/ai/src/api/anthropic-messages.ts:840`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/api/anthropic-messages.ts#L840) · [`packages/ai/src/api/anthropic-messages.ts:985`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/api/anthropic-messages.ts#L985) · [`packages/ai/src/api/anthropic-messages.ts:1028`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/api/anthropic-messages.ts#L1028) · [`packages/ai/src/models.ts:1289`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/models.ts#L1289) · [`packages/ai/test/anthropic-cache-write-1h-cost.test.ts:62`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/test/anthropic-cache-write-1h-cost.test.ts#L62) · [`packages/ai/test/anthropic-cache-write-1h-cost.test.ts:112`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/test/anthropic-cache-write-1h-cost.test.ts#L112)。 [差分案例](conformance.md#caseaiadaptersusage-anthropic)

## ai.adapters.usage-google

Google 两适配器将 thoughtsTokenCount 加入 output 且单列 reasoning，总数取原生 totalTokenCount。

实现与测试定位：[`packages/ai/src/api/google-generative-ai.ts:234`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/api/google-generative-ai.ts#L234) · [`packages/ai/src/api/google-vertex.ts:249`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/api/google-vertex.ts#L249) · [`packages/ai/src/models.ts:1289`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/models.ts#L1289) · [`packages/ai/test/google-raw-stop-reason.test.ts:220`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/test/google-raw-stop-reason.test.ts#L220)。 [差分案例](conformance.md#caseaiadaptersusage-google)

## ai.adapters.usage-openai

Chat 自算总数，Responses 取供应方总数；两个都从输入扣缓存拆分、输出包含 reasoning。

实现与测试定位：[`packages/ai/src/api/openai-responses-shared.ts:666`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/api/openai-responses-shared.ts#L666) · [`packages/ai/src/api/openai-completions.ts:565`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/api/openai-completions.ts#L565) · [`packages/ai/src/api/openai-completions.ts:1549`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/api/openai-completions.ts#L1549) · [`packages/ai/test/openai-completions-tool-choice.test.ts:1591`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/test/openai-completions-tool-choice.test.ts#L1591) · [`packages/ai/test/openai-responses-terminal-event.test.ts:396`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/test/openai-responses-terminal-event.test.ts#L396)。 [差分案例](conformance.md#caseaiadaptersusage-openai)

## ai.adapters.wire-strict

同一个 JSON-schema/grammar 工具在两个 OpenAI API 的声明 envelope 不同。

实现与测试定位：[`packages/ai/src/api/openai-responses-shared.ts:481`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/api/openai-responses-shared.ts#L481) · [`packages/ai/src/api/openai-completions.ts:1498`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/api/openai-completions.ts#L1498) · [`packages/ai/src/api/constrained-sampling.ts:251`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/api/constrained-sampling.ts#L251) · [`packages/ai/test/constrained-sampling.test.ts:92`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/test/constrained-sampling.test.ts#L92)。 [差分案例](conformance.md#caseaiadapterswire-strict)

## ai.classifier.openai-decision

OpenAI Decisions 每次调用把 bool 映射成 predicate，网关 504 直接返回错误。

实现与测试定位：[`packages/ai/src/api/openai-decisions.ts:43`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/api/openai-decisions.ts#L43) · [`packages/ai/src/api/openai-decisions.ts:146`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/api/openai-decisions.ts#L146) · [`packages/ai/src/api/classifier-shared.ts:71`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/api/classifier-shared.ts#L71)。 [差分案例](conformance.md#caseaiclassifieropenai-decision)

## ai.classifier.pi-decision

pi-decision 在答案验证前保存非空 responseId 和合法用量；问题缺答或概率超界会清空答案并返回错误。

实现与测试定位：[`packages/ai/src/api/pi-decision.ts:108`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/api/pi-decision.ts#L108) · [`packages/ai/src/api/pi-decision.ts:152`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/api/pi-decision.ts#L152) · [`packages/ai/test/pi-decision.test.ts:39`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/test/pi-decision.test.ts#L39)。 [差分案例](conformance.md#caseaiclassifierpi-decision)

## build.catalog.hydrate

离线 hydrate 从 typed catalog 生成分 provider 数据，用固定时间戳生成 manifest；validateOnly 结束后保留原目录。

实现与测试定位：[`packages/ai/scripts/hydrate-model-catalog.ts:37`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/scripts/hydrate-model-catalog.ts#L37) · [`nix/package.nix:20`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/nix/package.nix#L20)。 [差分案例](conformance.md#casebuildcataloghydrate)

## build.release.selection

公共发布集合只枚举 packages 的一级含 manifest 目录，按目录排序并过滤 private=true。

实现与测试定位：[`scripts/release-packages.mjs:8`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/scripts/release-packages.mjs#L8) · [`scripts/release-packages.test.mjs:13`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/scripts/release-packages.test.mjs#L13)。 [差分案例](conformance.md#casebuildreleaseselection)

## chord.reload.cycle

旧工作等待的依赖链若回到自己正在排空的代际，会以 unavailable/reload_cycle 终止，而无需等 drain 超时。

实现与测试定位：[`packages/chord/src/host/reload-cycle.ts:29`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/chord/src/host/reload-cycle.ts#L29) · [`packages/chord/src/host/reload-cycle.ts:81`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/chord/src/host/reload-cycle.ts#L81) · [`packages/chord/src/host/host.ts:1419`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/chord/src/host/host.ts#L1419) · [`packages/chord/test/host/reload-cycle.test.ts:48`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/chord/test/host/reload-cycle.test.ts#L48)。 [差分案例](conformance.md#casechordreloadcycle)

## chord.store.batch

副本批次在一个事务内保证序号连续，错误序列可回滚重试；记录计数与实际不符使当前 store 标为 diverged。

实现与测试定位：[`packages/chord/src/store/apply-batch.ts:50`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/chord/src/store/apply-batch.ts#L50) · [`packages/chord/src/store/store.ts:918`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/chord/src/store/store.ts#L918) · [`packages/chord/test/store/apply-batch.test.ts:257`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/chord/test/store/apply-batch.test.ts#L257)。 [差分案例](conformance.md#casechordstorebatch)

## codemode.branch.store

普通脚本从活动分支恢复 store，成功且有差量才追加对应的会话条目；失败保留已有输出。

实现与测试定位：[`packages/codemode/src/runtime/execution.ts:357`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/codemode/src/runtime/execution.ts#L357) · [`packages/codemode/src/runtime/execution.ts:429`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/codemode/src/runtime/execution.ts#L429) · [`packages/coding-agent/src/extensions/codemode/execute.ts:603`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/extensions/codemode/execute.ts#L603) · [`packages/coding-agent/src/extensions/codemode/execute.ts:292`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/extensions/codemode/execute.ts#L292) · [`packages/coding-agent/src/extensions/codemode/execute.ts:603`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/extensions/codemode/execute.ts#L603) · [`packages/coding-agent/test/suite/agent-session-codemode.test.ts:690`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/test/suite/agent-session-codemode.test.ts#L690)。 [差分案例](conformance.md#casecodemodebranchstore)

## codemode.declaration.char-budget

输入声明超出预算先移除注释约束，再超出则显示 unknown。

实现与测试定位：[`packages/codemode/src/declarations.ts:139`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/codemode/src/declarations.ts#L139) · [`packages/codemode/test/declarations.test.ts:185`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/codemode/test/declarations.test.ts#L185)。 [差分案例](conformance.md#casecodemodedeclarationchar-budget)

## codemode.image.mime-signature

图像 MIME 来自签名字节，指定的 data URI 媒体类型与签名冲突时以字节为准。

实现与测试定位：[`packages/codemode/src/runtime/prelude-source.ts:378`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/codemode/src/runtime/prelude-source.ts#L378) · [`packages/codemode/test/sandbox.test.ts:97`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/codemode/test/sandbox.test.ts#L97)。 [差分案例](conformance.md#casecodemodeimagemime-signature)

## codemode.inline.interrupt-budget

inline 跨工具等待累计轮询；即使禁用挂钟，耗尽轮询预算仍分类为 timeout。

实现与测试定位：[`packages/codemode/src/runtime/inline.ts:57`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/codemode/src/runtime/inline.ts#L57) · [`packages/codemode/src/runtime/vm.ts:238`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/codemode/src/runtime/vm.ts#L238) · [`packages/codemode/test/portable.test.ts:36`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/codemode/test/portable.test.ts#L36)。 [差分案例](conformance.md#casecodemodeinlineinterrupt-budget)

## codemode.options.first-line

options 只认首行且保留脚本行号；输出预算可为 0，超时只允许 1 到 2147483647。

实现与测试定位：[`packages/codemode/src/source.ts:56`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/codemode/src/source.ts#L56) · [`packages/codemode/src/source.ts:101`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/codemode/src/source.ts#L101) · [`packages/codemode/test/source.test.ts:13`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/codemode/test/source.test.ts#L13)。 [差分案例](conformance.md#casecodemodeoptionsfirst-line)

## codemode.remote.output-batch

远端批量转发输出，最终调用方仍按原顺序看到每条记录。

实现与测试定位：[`packages/codemode/src/runtime/remote.ts:135`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/codemode/src/runtime/remote.ts#L135) · [`packages/codemode/test/portable.test.ts:83`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/codemode/test/portable.test.ts#L83)。 [差分案例](conformance.md#casecodemoderemoteoutput-batch)

## codemode.remote.silent-rpc

远端的 RPC 已返回且未报告脚本终态时，宿主把执行归为 sandbox 失败。

实现与测试定位：[`packages/codemode/src/runtime/remote.ts:229`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/codemode/src/runtime/remote.ts#L229) · [`packages/codemode/test/portable.test.ts:134`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/codemode/test/portable.test.ts#L134)。 [差分案例](conformance.md#casecodemoderemotesilent-rpc)

## codemode.replay.order

受控 VM 先缓冲提前送达的应答，再按 seq 递增处理结果并推进虚拟时钟。

实现与测试定位：[`packages/codemode/src/runtime/execution.ts:260`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/codemode/src/runtime/execution.ts#L260) · [`packages/codemode/src/runtime/vm.ts:202`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/codemode/src/runtime/vm.ts#L202) · [`packages/codemode/test/deterministic.test.ts:159`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/codemode/test/deterministic.test.ts#L159)。 [差分案例](conformance.md#casecodemodereplayorder)

## codemode.store.snapshot-copy

load 解析新副本，store 只保留提交当时的 JSON。

实现与测试定位：[`packages/codemode/src/runtime/prelude-source.ts:288`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/codemode/src/runtime/prelude-source.ts#L288) · [`packages/codemode/test/sandbox.test.ts:444`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/codemode/test/sandbox.test.ts#L444)。 [差分案例](conformance.md#casecodemodestoresnapshot-copy)

## codemode.worker.release

Node sandbox 首个终止事件固定结果、取消待决工具，停止请求完成后允许返回；成功创建的 worker 配额在实际 exit 时释放。

实现与测试定位：[`packages/codemode/src/runtime/execution.ts:410`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/codemode/src/runtime/execution.ts#L410) · [`packages/codemode/src/runtime/host.ts:28`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/codemode/src/runtime/host.ts#L28) · [`packages/codemode/test/worker-lifetime.test.ts:71`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/codemode/test/worker-lifetime.test.ts#L71) · [`packages/codemode/test/worker-lifetime.test.ts:160`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/codemode/test/worker-lifetime.test.ts#L160)。 [差分案例](conformance.md#casecodemodeworkerrelease)

## coding.cli.print-result

text 模式最后一条 assistant 消息仅输出 text 块并逐块换行；length 输出已有文本同时报错退出，error/aborted 显示错误并返回 1。

实现与测试定位：[`packages/coding-agent/src/main.ts:109`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/main.ts#L109) · [`packages/coding-agent/src/modes/print-mode.ts:127`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/modes/print-mode.ts#L127)。 [差分案例](conformance.md#casecodingcliprint-result)

## coding.cli.sdk-resources

CLI 将内置扩展工厂显式传入资源加载器。SDK 裸调从空内置工厂列表开始，自建 SettingsManager 默认读项目设置；显式 sessionManager 还可决定默认 cwd。

实现与测试定位：[`packages/coding-agent/src/main.ts:605`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/main.ts#L605) · [`packages/coding-agent/src/extensions/index.ts:7`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/extensions/index.ts#L7) · [`packages/coding-agent/src/core/sdk.ts:191`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/core/sdk.ts#L191) · [`packages/coding-agent/src/core/resource-loader.ts:409`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/core/resource-loader.ts#L409) · [`packages/coding-agent/test/sdk-session-manager.test.ts:49`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/test/sdk-session-manager.test.ts#L49)。 [差分案例](conformance.md#casecodingclisdk-resources)

## coding.commands.discovery

交互式命令补全按四个来源合并。llama、mcp 源自扩展注册。以静态命令原名注册的扩展不会加入补全，skill 命令只在对应设置启用时出现。

实现与测试定位：[`packages/coding-agent/src/core/slash-commands.ts:19`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/core/slash-commands.ts#L19) · [`packages/coding-agent/src/modes/interactive/interactive-mode.ts:867`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/modes/interactive/interactive-mode.ts#L867) · [`packages/coding-agent/src/extensions/mcp/index.ts:1258`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/extensions/mcp/index.ts#L1258) · [`packages/coding-agent/src/extensions/llama/index.ts:183`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/extensions/llama/index.ts#L183)。 [差分案例](conformance.md#casecodingcommandsdiscovery)

## coding.config.agent-directory

1.6.1 默认可从 PI_CODING_AGENT_DIR 指定配置目录；--agent-dir 在产品 parser 作为潜在扩展参数，未注册时走未知参数诊断。

实现与测试定位：[`packages/coding-agent/src/config.ts:609`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/config.ts#L609) · [`packages/coding-agent/src/cli/args.ts:239`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/cli/args.ts#L239) · [`packages/coding-agent/src/core/agent-session-services.ts:93`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/core/agent-session-services.ts#L93) · [`packages/coding-agent/test/args.test.ts:533`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/test/args.test.ts#L533)。 [差分案例](conformance.md#casecodingconfigagent-directory)

## coding.context.worktree

每个目录只加载第一个可读的 context 文件。上下文通常累加；嵌入主仓的 linked worktree 有自己的同名文件时，专门去掉主仓层的重复项。

实现与测试定位：[`packages/coding-agent/src/core/resource-loader.ts:214`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/core/resource-loader.ts#L214) · [`packages/coding-agent/test/resource-loader.test.ts:1320`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/test/resource-loader.test.ts#L1320)。 [差分案例](conformance.md#casecodingcontextworktree)

## coding.extensions.hello

扩展可通过宿主 pi-ai 的兼容导出取得 TypeBox，以默认导出的 factory 注册共享 SDK 的工具并同时返回模型文本与 details。

实现与测试定位：[`packages/coding-agent/examples/extensions/hello.ts:5`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/examples/extensions/hello.ts#L5) · [`packages/coding-agent/src/core/extensions/loader.ts:91`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/core/extensions/loader.ts#L91) · [`packages/coding-agent/src/core/extensions/loader.ts:595`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/core/extensions/loader.ts#L595) · [`packages/coding-agent/src/core/extensions/loader.ts:641`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/core/extensions/loader.ts#L641)。 [差分案例](conformance.md#casecodingextensionshello)

## coding.extensions.replaceable

扩展替换以同类注册名为键，仅不可替换扩展占据冲突表。两个都标为 replaceable 的扩展可以同时通过加载器的过滤。

实现与测试定位：[`packages/coding-agent/src/core/resource-loader.ts:149`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/core/resource-loader.ts#L149) · [`packages/coding-agent/test/resource-loader.test.ts:1125`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/test/resource-loader.test.ts#L1125)。 [差分案例](conformance.md#casecodingextensionsreplaceable)

## coding.extensions.session-generation

替换会话时在旧上下文有效期内结束旧运行、通知 shutdown，并同步拆除宿主 UI；之后旧 context 失效，新宿主 rebind 完成后才调用 withSession。

实现与测试定位：[`packages/coding-agent/src/core/agent-session-runtime.ts:152`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/core/agent-session-runtime.ts#L152) · [`packages/coding-agent/src/core/agent-session-runtime.ts:186`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/core/agent-session-runtime.ts#L186) · [`packages/coding-agent/src/core/extensions/loader.ts:199`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/core/extensions/loader.ts#L199) · [`packages/coding-agent/test/agent-session-runtime-events.test.ts:159`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/test/agent-session-runtime-events.test.ts#L159)。 [差分案例](conformance.md#casecodingextensionssession-generation)

## coding.prompt.placeholders

模板命令只替换一次。引号仅在参数起始处开启，保留显式空字符串；默认表达式在值为空时生效。

实现与测试定位：[`packages/coding-agent/src/core/prompt-templates.ts:25`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/core/prompt-templates.ts#L25) · [`packages/coding-agent/src/core/prompt-templates.ts:92`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/core/prompt-templates.ts#L92) · [`packages/coding-agent/src/core/prompt-templates.ts:325`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/core/prompt-templates.ts#L325)。 [差分案例](conformance.md#casecodingpromptplaceholders)

## coding.rpc.dialog-cancel

RPC select/input/confirm 的请求带新 id，收到 signal、timeout 或 cancelled 返回各方法缺省值；交互 TUI 的 blockedKind 未写入这三种 RPC 请求。

实现与测试定位：[`packages/coding-agent/src/modes/rpc/rpc-mode.ts:95`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/modes/rpc/rpc-mode.ts#L95) · [`packages/coding-agent/src/modes/rpc/rpc-mode.ts:775`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/modes/rpc/rpc-mode.ts#L775) · [`packages/coding-agent/src/modes/interactive/interactive-mode.ts:2947`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/modes/interactive/interactive-mode.ts#L2947)。 [差分案例](conformance.md#casecodingrpcdialog-cancel)

## coding.rpc.empty-assistant-text

当最近助手回复无可用文字时，RPC get_last_assistant_text 的成功帧含空对象 data。JSON 编码会省略 undefined 属性；同版客户端取 data.text 得 undefined。

实现与测试定位：[`packages/coding-agent/src/core/agent-session.ts:4527`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/core/agent-session.ts#L4527) · [`packages/coding-agent/src/modes/rpc/rpc-mode.ts:60`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/modes/rpc/rpc-mode.ts#L60) · [`packages/coding-agent/src/modes/rpc/rpc-mode.ts:663`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/modes/rpc/rpc-mode.ts#L663) · [`packages/coding-agent/src/modes/rpc/jsonl.ts:10`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/modes/rpc/jsonl.ts#L10) · [`packages/coding-agent/src/modes/rpc/rpc-client.ts:435`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/modes/rpc/rpc-client.ts#L435) · [`packages/coding-agent/test/rpc.test.ts:293`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/test/rpc.test.ts#L293)。 [差分案例](conformance.md#casecodingrpcempty-assistant-text)

## coding.rpc.entries-cursor

get_entries 从原始追加历史返回记录及当前 leafId，since 为独占游标，已经压缩的条目仍可查询。

实现与测试定位：[`packages/coding-agent/src/modes/rpc/rpc-mode.ts:645`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/modes/rpc/rpc-mode.ts#L645) · [`packages/coding-agent/test/rpc.test.ts:350`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/test/rpc.test.ts#L350)。 [差分案例](conformance.md#casecodingrpcentries-cursor)

## coding.rpc.framing

RPC 按 LF 分帧，增量解码 UTF-8，每帧最多去除一个末尾 CR，EOF 交付非空尾片。

实现与测试定位：[`packages/coding-agent/src/modes/rpc/jsonl.ts:10`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/modes/rpc/jsonl.ts#L10) · [`packages/coding-agent/test/rpc-jsonl.test.ts:5`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/test/rpc-jsonl.test.ts#L5) · [`packages/coding-agent/test/rpc-jsonl.test.ts:48`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/test/rpc-jsonl.test.ts#L48)。 [差分案例](conformance.md#casecodingrpcframing)

## coding.rpc.handled-wait

RpcClient.promptAndWait 在发送请求前就开始收集事件，无条件等待 agent_settled。扩展就地 handled 且没有其他 run 时，辅助方法最终因等待超时抛错。

实现与测试定位：[`packages/coding-agent/src/modes/rpc/rpc-client.ts:192`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/modes/rpc/rpc-client.ts#L192) · [`packages/coding-agent/src/modes/rpc/rpc-client.ts:488`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/modes/rpc/rpc-client.ts#L488)。 [差分案例](conformance.md#casecodingrpchandled-wait)

## coding.rpc.prompt-preflight

prompt 成功确认与请求 ID 关联；扩展消费、流中排队与启动分别回 handled、queued、started；预检失败只发失败响应。

实现与测试定位：[`packages/coding-agent/src/modes/rpc/rpc-mode.ts:409`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/modes/rpc/rpc-mode.ts#L409) · [`packages/coding-agent/src/core/agent-session.ts:2177`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/core/agent-session.ts#L2177) · [`packages/coding-agent/src/core/agent-session.ts:2221`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/core/agent-session.ts#L2221) · [`packages/coding-agent/test/rpc-prompt-response-semantics.test.ts:230`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/test/rpc-prompt-response-semantics.test.ts#L230)。 [差分案例](conformance.md#casecodingrpcprompt-preflight)

## coding.session.context-edit

投影沿当前 leaf 的 parentId 链计算，仅用最新压缩摘要，对每个目标采用当前有效范围内的最后一次 context_edit；原始条目保持可读。

实现与测试定位：[`packages/coding-agent/src/core/session-manager.ts:476`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/core/session-manager.ts#L476) · [`packages/coding-agent/src/core/session-manager.ts:522`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/core/session-manager.ts#L522) · [`packages/coding-agent/test/session-context-edit.test.ts:36`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/test/session-context-edit.test.ts#L36) · [`packages/coding-agent/test/session-context-edit.test.ts:119`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/test/session-context-edit.test.ts#L119)。 [差分案例](conformance.md#casecodingsessioncontext-edit)

## coding.session.first-write

新落盘会话预分配路径；首次 user 或 assistant 消息触发独占创建并写入此前所有记录，随后追加。写失败撤销当前内存索引与叶子。

实现与测试定位：[`packages/coding-agent/src/core/session-manager.ts:1069`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/core/session-manager.ts#L1069) · [`packages/coding-agent/src/core/session-manager.ts:1172`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/core/session-manager.ts#L1172)。 [差分案例](conformance.md#casecodingsessionfirst-write)

## coding.session.fork-other-branch

默认 before 的 fork 可选另一分支上已存在的用户消息，寻找父链的起点由所选节点决定。

实现与测试定位：[`packages/coding-agent/src/core/agent-session-runtime.ts:281`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/core/agent-session-runtime.ts#L281) · [`packages/coding-agent/src/core/session-manager.ts:1491`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/core/session-manager.ts#L1491) · [`packages/coding-agent/src/modes/rpc/rpc-mode.ts:626`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/modes/rpc/rpc-mode.ts#L626) · [`packages/coding-agent/src/core/session-manager.ts:1654`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/core/session-manager.ts#L1654) · [`packages/coding-agent/src/core/session-manager.ts:1434`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/core/session-manager.ts#L1434) · [`packages/coding-agent/src/core/agent-session.ts:4341`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/core/agent-session.ts#L4341)。 [差分案例](conformance.md#casecodingsessionfork-other-branch)

## coding.settings.notices

旧 showCacheMissNotices 布尔值填充四个 notices 字段，已显式设置的子键优先；setNotice 针对全局单键保存。

实现与测试定位：[`packages/coding-agent/src/core/settings-manager.ts:412`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/core/settings-manager.ts#L412) · [`packages/coding-agent/src/core/settings-manager.ts:1463`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/core/settings-manager.ts#L1463) · [`packages/coding-agent/src/core/settings-defaults.ts:56`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/core/settings-defaults.ts#L56) · [`packages/coding-agent/test/settings-manager.test.ts:177`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/test/settings-manager.test.ts#L177)。 [差分案例](conformance.md#casecodingsettingsnotices)

## coding.shell.command-prefix

内置 Bash 工具与 AgentSession.executeBash 均使用一个 LF 将非空 shellCommandPrefix 连接至当前命令，每次本地执行启动新的 shell。

实现与测试定位：[`packages/coding-agent/src/core/tools/bash.ts:122`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/core/tools/bash.ts#L122) · [`packages/coding-agent/src/core/tools/bash.ts:294`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/core/tools/bash.ts#L294) · [`packages/coding-agent/src/core/agent-session.ts:4016`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/core/agent-session.ts#L4016) · [`packages/coding-agent/test/tools.test.ts:776`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/test/tools.test.ts#L776)。 [差分案例](conformance.md#casecodingshellcommand-prefix)

## coding.system.prompt-sections

结构化 system prompt 支持分段 diff。customPrompt 替换默认 preamble/tools/rules/docs，而强制提供的 forceSystemPrompt（含空串）可使完整提示变为不带 sections 的单一内容。

实现与测试定位：[`packages/coding-agent/src/core/system-prompt.ts:144`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/core/system-prompt.ts#L144) · [`packages/coding-agent/src/core/system-prompt.ts:198`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/core/system-prompt.ts#L198)。 [差分案例](conformance.md#casecodingsystemprompt-sections)

## coding.telemetry.attribution

安装版本上报和选定 provider attribution 共用 PI_TELEMETRY/enableInstallTelemetry；analytics 默认为 false，UA 版本标识与独立更新检查各有自己的规则。

实现与测试定位：[`packages/coding-agent/src/core/telemetry.ts:3`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/core/telemetry.ts#L3) · [`packages/coding-agent/src/core/client-identity.ts:10`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/core/client-identity.ts#L10) · [`packages/coding-agent/src/modes/interactive/interactive-mode.ts:1520`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/modes/interactive/interactive-mode.ts#L1520) · [`packages/coding-agent/src/utils/version-check.ts:97`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/utils/version-check.ts#L97) · [`packages/coding-agent/test/sdk-client-identity.test.ts:142`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/test/sdk-client-identity.test.ts#L142)。 [差分案例](conformance.md#casecodingtelemetryattribution)

## coding.terminal.status

交互终端上报 OSC 7501 状态，按当前最后一个阻塞项、压缩和运行状态选择，事件重复去重；终态使用最终结果或首行错误。

实现与测试定位：[`packages/coding-agent/src/modes/interactive/program-status-reporter.ts:40`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/modes/interactive/program-status-reporter.ts#L40) · [`packages/coding-agent/src/modes/interactive/program-status-reporter.ts:84`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/modes/interactive/program-status-reporter.ts#L84) · [`packages/coding-agent/test/program-status-reporter.test.ts:49`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/test/program-status-reporter.test.ts#L49)。 [差分案例](conformance.md#casecodingterminalstatus)

## coding.tools.mutation-order

edit 与 write 对同一文件共享异步队列。取消不释放在途文件操作的互斥；已存在的符号链接别名通过 realpath 汇合。

实现与测试定位：[`packages/coding-agent/src/core/tools/file-mutation-queue.ts:16`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/core/tools/file-mutation-queue.ts#L16) · [`packages/coding-agent/test/file-mutation-queue.test.ts:176`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/test/file-mutation-queue.test.ts#L176) · [`packages/coding-agent/test/file-mutation-queue.test.ts:221`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/test/file-mutation-queue.test.ts#L221)。 [差分案例](conformance.md#casecodingtoolsmutation-order)

## coding.tools.text-units

工具截断分别使用行、UTF-8 字节或 UTF-16 单位；grep 的行限按 UTF-16 切片并避开有效代理对，头部首行字节超限返回空内容。

实现与测试定位：[`packages/coding-agent/src/core/tools/truncate.ts:82`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/core/tools/truncate.ts#L82) · [`packages/coding-agent/src/core/tools/truncate.ts:256`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/core/tools/truncate.ts#L256) · [`packages/coding-agent/test/truncate-surrogates.test.ts:12`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/test/truncate-surrogates.test.ts#L12)。 [差分案例](conformance.md#casecodingtoolstext-units)

## coding.trust.resolution

CLI 信任判定区分受保护项目资源、已保存决策与扩展裁决；ask 在无 UI 模式默认拒绝；未授权的项目设置不进入运行时。

实现与测试定位：[`packages/coding-agent/src/core/project-trust.ts:48`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/core/project-trust.ts#L48) · [`packages/coding-agent/src/core/resource-loader.ts:541`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/core/resource-loader.ts#L541) · [`packages/coding-agent/src/core/settings-manager.ts:368`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/core/settings-manager.ts#L368)。 [差分案例](conformance.md#casecodingtrustresolution)

## coding.tui.blocked-kind

交互 select/input 的终端阻塞状态默认 question，confirm 默认 permission；显式 blockedKind 决定报告分类，取消按方法各自返回。

实现与测试定位：[`packages/coding-agent/src/modes/interactive/interactive-mode.ts:2927`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/modes/interactive/interactive-mode.ts#L2927) · [`packages/coding-agent/src/modes/interactive/interactive-mode.ts:2968`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/modes/interactive/interactive-mode.ts#L2968) · [`packages/coding-agent/test/interactive-mode-extension-dialogs.test.ts:136`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/test/interactive-mode-extension-dialogs.test.ts#L136)。 [差分案例](conformance.md#casecodingtuiblocked-kind)

## durable.storage.group-order

写入分组保留各项独立序号和发布顺序；对未发布键的读等待对应提交。

实现与测试定位：[`packages/durable/test/session-group-commit.test.ts:101`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/durable/test/session-group-commit.test.ts#L101) · [`packages/durable/src/session/writer.ts:96`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/durable/src/session/writer.ts#L96) · [`packages/durable/src/session/writer.ts:215`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/durable/src/session/writer.ts#L215) · [`packages/durable/test/session-group-commit.test.ts:170`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/durable/test/session-group-commit.test.ts#L170)。 [差分案例](conformance.md#casedurablestoragegroup-order)

## durable.tools.recovery

持久化执行意图先于工具启动；恢复仅在旧新双方都允许 replay=safe 时再次运行。默认 unsafe 保存已提交部分输出，并产生中断错误结果。

实现与测试定位：[`packages/durable/src/harness/tool.ts:197`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/durable/src/harness/tool.ts#L197) · [`packages/durable/src/harness/tool.ts:236`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/durable/src/harness/tool.ts#L236) · [`packages/durable/test/harness-tools-recovery.test.ts:109`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/durable/test/harness-tools-recovery.test.ts#L109)。 [差分案例](conformance.md#casedurabletoolsrecovery)

## env.frame.binary

帧体长 9 至 16 MiB、大端整数、JSON 段与原始负载分开；daemon 读长度头遇到 UnexpectedEof 按 EOF，读 body 中断传播 I/O 错误。

实现与测试定位：[`packages/env/daemon/src/frame.rs:49`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/env/daemon/src/frame.rs#L49) · [`packages/env/daemon/src/frame.rs:106`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/env/daemon/src/frame.rs#L106) · [`packages/env/src/connection.ts:437`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/env/src/connection.ts#L437)。 [差分案例](conformance.md#caseenvframebinary)

## env.transport.session

请求按 daemon 会话代际绑定；断线拒绝在途请求，新 daemon 不接收旧句柄，已就绪进程退出即可失败。

实现与测试定位：[`packages/env/src/connection.ts:250`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/env/src/connection.ts#L250) · [`packages/env/src/connection.ts:366`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/env/src/connection.ts#L366) · [`packages/env/src/connection.ts:401`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/env/src/connection.ts#L401) · [`packages/env/test/connection.test.ts:208`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/env/test/connection.test.ts#L208)。 [差分案例](conformance.md#caseenvtransportsession)

## evals.harness.restore-env

进入评测时移除 PI_EVAL_* 并替换 home 和 agent 目录，返回的 restore 恢复原环境。

实现与测试定位：[`packages/evals/src/harness.ts:82`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/evals/src/harness.ts#L82) · [`packages/evals/test/harness.test.ts:40`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/evals/test/harness.test.ts#L40)。 [差分案例](conformance.md#caseevalsharnessrestore-env)

## evals.plan.variant-order

文档评测以套件/用例唯一标识，按轮次奇偶反转两组顺序。

实现与测试定位：[`packages/evals/src/plan.ts:21`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/evals/src/plan.ts#L21) · [`packages/evals/test/plan.test.ts:24`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/evals/test/plan.test.ts#L24)。 [差分案例](conformance.md#caseevalsplanvariant-order)

## evals.report.incomplete

同一套件有任意不完整配对时不发布 headline pass rate 与 lift，保留可用配对的其他指标。

实现与测试定位：[`packages/evals/src/report.ts:250`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/evals/src/report.ts#L250) · [`packages/evals/src/report.ts:365`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/evals/src/report.ts#L365) · [`packages/evals/src/cli.ts:186`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/evals/src/cli.ts#L186)。 [差分案例](conformance.md#caseevalsreportincomplete)

## evals.report.session-model-mismatch

会话快照在模型身份校验前写入；不匹配的观测记录为 errored。

实现与测试定位：[`packages/evals/src/report.ts:122`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/evals/src/report.ts#L122) · [`packages/evals/src/report.ts:147`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/evals/src/report.ts#L147) · [`packages/evals/test/report.test.ts:187`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/evals/test/report.test.ts#L187)。 [差分案例](conformance.md#caseevalsreportsession-model-mismatch)

## evals.tui.footer-score

底栏 judge 的文字相似率只写入 metadata，二元得分取决于 valid 检查。

实现与测试定位：[`packages/evals/evals/tui.docs.eval.ts:15`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/evals/evals/tui.docs.eval.ts#L15) · [`packages/evals/evals/tui.docs.eval.ts:207`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/evals/evals/tui.docs.eval.ts#L207)。 [差分案例](conformance.md#caseevalstuifooter-score)

## extension.bus.reentry

emit 同步进入已注册回调的第一个 await 前段；emit 不等待其异步尾段。事件处理错误写 stderr，取消订阅影响后续发射。

实现与测试定位：[`packages/coding-agent/src/core/event-bus.ts:12`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/core/event-bus.ts#L12)。 [差分案例](conformance.md#caseextensionbusreentry)

## extension.npm.duration

示例扩展从自己的依赖导入 ms 并向宿主注册 parse_duration，合法时返回文字与空 details，解析失败抛错。

实现与测试定位：[`packages/coding-agent/examples/extensions/with-deps/index.ts:7`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/examples/extensions/with-deps/index.ts#L7) · [`packages/coding-agent/src/core/extensions/loader.ts:587`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/core/extensions/loader.ts#L587)。 [差分案例](conformance.md#caseextensionnpmduration)

## mcp.oauth.refresh-stale

刷新前在存储锁内核对 access token；若持久值已经轮换，基于旧 token 的挑战不再重复刷新。

实现与测试定位：[`packages/mcp/src/oauth/auth-provider.ts:57`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/mcp/src/oauth/auth-provider.ts#L57) · [`packages/mcp/test/auth-provider.test.ts:47`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/mcp/test/auth-provider.test.ts#L47)。 [差分案例](conformance.md#casemcpoauthrefresh-stale)

## mcp.progress.timeout

带进度 token 的有效通知续订该请求计时；超时的 initialize 不发送取消通知。

实现与测试定位：[`packages/mcp/src/client.ts:397`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/mcp/src/client.ts#L397) · [`packages/mcp/src/client.ts:538`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/mcp/src/client.ts#L538) · [`packages/mcp/test/client.test.ts:185`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/mcp/test/client.test.ts#L185) · [`packages/mcp/test/client.test.ts:293`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/mcp/test/client.test.ts#L293)。 [差分案例](conformance.md#casemcpprogresstimeout)

## mcp.result.missing-content

MCP 工具结果若省略 content 则补空数组；非数组的显式 content 会被拒绝，structuredContent 可包含其他 JSON 类型。

实现与测试定位：[`packages/mcp/src/client.ts:145`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/mcp/src/client.ts#L145) · [`packages/mcp/test/client.test.ts:274`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/mcp/test/client.test.ts#L274)。 [差分案例](conformance.md#casemcpresultmissing-content)

## mcp.retry.operation

Pi 的只读资源请求遇瞬时 HTTP 错误最多重试一次；工具调用遇相同错误直接失败，已知会话过期则两类请求都可重建会话重试一次。

实现与测试定位：[`packages/coding-agent/src/extensions/mcp/runtime.ts:248`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/extensions/mcp/runtime.ts#L248) · [`packages/mcp/src/transports/streamable-http.ts:401`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/mcp/src/transports/streamable-http.ts#L401) · [`packages/coding-agent/test/mcp-extension.test.ts:518`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/test/mcp-extension.test.ts#L518) · [`packages/coding-agent/test/mcp-extension.test.ts:689`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/test/mcp-extension.test.ts#L689) · [`packages/coding-agent/src/extensions/mcp/runtime.ts:50`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/extensions/mcp/runtime.ts#L50) · [`packages/coding-agent/src/extensions/mcp/runtime.ts:239`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/extensions/mcp/runtime.ts#L239) · [`packages/coding-agent/src/extensions/mcp/runtime.ts:342`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/extensions/mcp/runtime.ts#L342) · [`packages/coding-agent/test/mcp-extension.test.ts:518`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/test/mcp-extension.test.ts#L518) · [`packages/coding-agent/test/mcp-extension.test.ts:689`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/test/mcp-extension.test.ts#L689)。 [差分案例](conformance.md#casemcpretryoperation)

## mcp.stdio.lf

stdout 按 LF 字节分帧，整行解码后去尾 CR；非空未终止 EOF 尾片报错并丢弃。

实现与测试定位：[`packages/mcp/src/transports/lines.ts:40`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/mcp/src/transports/lines.ts#L40) · [`packages/mcp/src/transports/lines.ts:89`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/mcp/src/transports/lines.ts#L89) · [`packages/mcp/test/lines.test.ts:36`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/mcp/test/lines.test.ts#L36)。 [差分案例](conformance.md#casemcpstdiolf)

## models.catalog.same-id

生成目录按 provider 和种类对 ID 去重，保留第一个。运行时扁平化已分组数据时，重复的同类同 ID 键保留后一个值；同名但不同种类的模型分别可见。

实现与测试定位：[`packages/ai/catalog/generate.ts:91`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/catalog/generate.ts#L91) · [`packages/ai/src/model-catalog.ts:53`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/ai/src/model-catalog.ts#L53)。 [差分案例](conformance.md#casemodelscatalogsame-id)

## p2.server.selection

内置插件优先占名，用户目录中的其余插件加入集合后一同排序。服务端在本次启动读 settings 的 telemetry 开关。

实现与测试定位：[`apps/p2/src/hosts/server.ts:152`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/apps/p2/src/hosts/server.ts#L152)。 [差分案例](conformance.md#casep2serverselection)

## p2.voice.preroll

VAD 每 512 采样点处理一次。pre-roll 只补入原片段之前的连续样本，以保留的历史、检测位置和上一段末尾共同限制。

实现与测试定位：[`apps/p2/voice-server/segmenter.py:35`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/apps/p2/voice-server/segmenter.py#L35) · [`apps/p2/voice-server/test_segmenter.py:65`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/apps/p2/voice-server/test_segmenter.py#L65)。 [差分案例](conformance.md#casep2voicepreroll)

## p2mac.bridge.theme

WebKit bridge 在主 frame 与该 brain 自有 origin 同时成立时处理 theme 消息；合法 set-theme 落地后回送 preference。

实现与测试定位：[`apps/p2-mac/Sources/P2Mac/HostBridge.swift:44`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/apps/p2-mac/Sources/P2Mac/HostBridge.swift#L44)。 [差分案例](conformance.md#casep2macbridgetheme)

## p3.config.port

缺少配置时默认数据目录建议 8789，其他数据目录用 0 请求空闲端口；已写入的 port 必须为 1..65535 的整数。

实现与测试定位：[`apps/p3/src/pi.ts:22`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/apps/p3/src/pi.ts#L22) · [`apps/p3/test/command.test.ts:61`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/apps/p3/test/command.test.ts#L61)。 [差分案例](conformance.md#casep3configport)

## p3.supervisor.crash

supervisor 用子进程发来的第一条 IPC 消息标记监听成功。收到消息后异常退出才重启，正常退出或启动失败结束监督。

实现与测试定位：[`apps/p3/src/supervisor.ts:19`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/apps/p3/src/supervisor.ts#L19) · [`apps/p3/src/supervisor.ts:50`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/apps/p3/src/supervisor.ts#L50)。 [差分案例](conformance.md#casep3supervisorcrash)

## p3.worker.idle-close

worker 主动报告 idle 时先等 store 队列结算，向父进程发送 closed 并等待发送回调，再关闭 host 与 store。外部 shutdown 跳过主动通知；3 秒强制退出可截断清理。

实现与测试定位：[`apps/p3/src/worker.ts:43`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/apps/p3/src/worker.ts#L43) · [`apps/p3/src/api/v1/control.ts:20`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/apps/p3/src/api/v1/control.ts#L20)。 [差分案例](conformance.md#casep3workeridle-close)

## schema.coercion.optional-null

compile 的 validate 严格检查。coerce:true 的 parse 先处理可选 null 再转换类型，输入不受修改。

实现与测试定位：[`packages/schema/src/validator.ts:56`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/schema/src/validator.ts#L56) · [`packages/schema/src/coerce.ts:5`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/schema/src/coerce.ts#L5) · [`packages/schema/test/coerce.test.ts:315`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/schema/test/coerce.test.ts#L315)。 [差分案例](conformance.md#caseschemacoercionoptional-null)

## session.compaction.threshold

shouldCompact 用严格大于比较；投影中最新 context_edit 或压缩条目会使更早的使用量失效，重新从可见消息估算。

实现与测试定位：[`packages/coding-agent/src/core/compaction/compaction.ts:126`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/core/compaction/compaction.ts#L126) · [`packages/coding-agent/src/core/compaction/compaction.ts:227`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/core/compaction/compaction.ts#L227)。 [差分案例](conformance.md#casesessioncompactionthreshold)

## settings.install-telemetry.env

只要 PI_TELEMETRY 已定义便优先于设置；1、true 或 yes（后两者忽略大小写）为真，其他字符串为假。

实现与测试定位：[`packages/coding-agent/src/core/telemetry.ts:3`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/core/telemetry.ts#L3)。 [差分案例](conformance.md#casesettingsinstall-telemetryenv)

## telemetry.noop.admission

NOOP 上下文仍同步调用业务回调；嵌套共享同一冻结 span，并透传返回值或拒绝原因。

实现与测试定位：[`packages/telemetry/src/noop.ts:4`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/telemetry/src/noop.ts#L4) · [`packages/telemetry/test/telemetry.test.ts:138`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/telemetry/test/telemetry.test.ts#L138)。 [差分案例](conformance.md#casetelemetrynoopadmission)

## telemetry.render.order

renderTrace 依开始时间稳定排序根及兄弟，并以缩进展示层级。

实现与测试定位：[`packages/telemetry/src/render.ts:28`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/telemetry/src/render.ts#L28) · [`packages/telemetry/test/render.test.ts:119`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/telemetry/test/render.test.ts#L119)。 [差分案例](conformance.md#casetelemetryrenderorder)

## telemetry.store.visibility

内存记录器可拍摄进行中 span 快照；Store 只返回已结束 span，显式 ok 亦可保留于抛错的回调。

实现与测试定位：[`packages/telemetry/src/memory.ts:213`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/telemetry/src/memory.ts#L213) · [`packages/telemetry/src/memory.ts:368`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/telemetry/src/memory.ts#L368) · [`packages/telemetry/src/testing/conformance.ts:268`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/telemetry/src/testing/conformance.ts#L268) · [`packages/telemetry/test/store-conformance.ts:22`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/telemetry/test/store-conformance.ts#L22) · [`packages/telemetry/src/memory.ts:470`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/telemetry/src/memory.ts#L470)。 [差分案例](conformance.md#casetelemetrystorevisibility)

## tools.truncate.head-tail

首行超出字节预算时 head 给空结果；tail 在超长末行保留完整 UTF-8 码点组成的后缀。

实现与测试定位：[`packages/coding-agent/src/core/tools/truncate.ts:47`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/core/tools/truncate.ts#L47) · [`packages/coding-agent/src/core/tools/truncate.ts:82`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/core/tools/truncate.ts#L82) · [`packages/coding-agent/src/core/tools/truncate.ts:203`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/core/tools/truncate.ts#L203) · [`packages/coding-agent/src/core/tools/truncate.ts:256`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/coding-agent/src/core/tools/truncate.ts#L256)。 [差分案例](conformance.md#casetoolstruncatehead-tail)

## tui.keyboard.modified-enter

在 Kitty 状态关闭时，Pi 仍能把 xterm modifyOtherKeys 的 Shift/Ctrl/Alt+Enter 解成三个不同键；未修饰回车保持 Enter。

实现与测试定位：[`packages/tui/src/keys.ts:967`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/tui/src/keys.ts#L967) · [`packages/tui/test/keys.test.ts:232`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/tui/test/keys.test.ts#L232)。 [差分案例](conformance.md#casetuikeyboardmodified-enter)

## tui.overlay.focus

可见 nonCapturing overlay 创建时不夺焦；显式 focus 能切换输入目标，关闭后恢复。

实现与测试定位：[`packages/tui/src/tui.ts:853`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/tui/src/tui.ts#L853) · [`packages/tui/test/overlay-non-capturing.test.ts:55`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/tui/test/overlay-non-capturing.test.ts#L55)。 [差分案例](conformance.md#casetuioverlayfocus)

## tui.status.osc7501

OSC 7501 仅在 blocked 附上 kind；消息净化后以 2048 UTF-8 字节为上限，完整码点 base64 后编码。

实现与测试定位：[`packages/tui/src/program-status.ts:29`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/tui/src/program-status.ts#L29) · [`packages/tui/test/program-status.test.ts:12`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/tui/test/program-status.test.ts#L12)。 [差分案例](conformance.md#casetuistatusosc7501)

## tui.width.flag

终端的单个区域指示符和完整国旗均占两列；流式中间状态保持一致宽度。

实现与测试定位：[`packages/tui/src/utils.ts:264`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/tui/src/utils.ts#L264) · [`packages/tui/src/utils.ts:325`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/tui/src/utils.ts#L325) · [`packages/tui/test/regression-regional-indicator-width.test.ts:5`](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/tui/test/regression-regional-indicator-width.test.ts#L5)。 [差分案例](conformance.md#casetuiwidthflag)
