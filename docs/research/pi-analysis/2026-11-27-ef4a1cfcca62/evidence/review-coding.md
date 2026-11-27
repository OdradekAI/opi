# 独立静态复核 · 运行时三条主链

复核对象为 Pi `ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe`。coding-agent 分析者独立阅读对应实现、原始测试断言及 runtime 组的契约和验收输入。以下为静态判定。追踪测试的断言不能替代执行结果。

| 契约 | 核对结果与证据 |
|---|---|
| `agent.tools.order` | 对于两个均进入 execute 的有效并行工具成立。逐项 await prepare，后以 Promise.all 启动有效执行；tool_execution_end 按执行完成可倒序，成批完成后按模型顺序发 toolResult。实际测试断言在 `packages/agent/test/agent-loop.test.ts:790–812`。立即失败的准备分支在准备后续调用前就可发出 end，因此不能归纳为所有 start 始终先于所有 end。见 `packages/agent/src/agent-loop.ts:603–653`。 |
| `ai.classifier.pi-decision` | 200 响应先保存非空 responseId，再解析 usage，最后按所有问题解析答案；若概率越界，catch 只清空 answers，保留已得到的 ID 与计费。参见 `packages/ai/src/api/pi-decision.ts:49–75,137–149,178–189`。原测试 context 同时含 approved、sentiment、urgency，为使概率从 1.1 改到 1 时能成功，重放输入必须仅传 approved 并提供测试 apiKey。否则缺答也能导致错误。共享发送器没有 apiKey 会在发请求前抛出。参见 `packages/ai/test/pi-decision.test.ts:17–36`、`packages/ai/src/api/classifier-shared.ts:63–93`。OpenAI Decisions 的 HTTP 504 单次失败、保留已取得的 usage、未赋 responseId 都与 `packages/ai/src/api/openai-decisions.ts:146–195` 一致。 |
| `durable.storage.group-order` | 此测试只有一个 SessionImpl，共享 Writer 的三个 ConversationId 的文档互异。存储挂起时另两个事务回调可先走完，其 commit Promise 仍待发布；随后物理写入批大小为 1、2，三个 seq 独立且依序兑现。同一键的读需等已接纳写入发布。原先对“三个会话”的措辞需要限定到三个 conversation，证据不能推出三个独立 Session/进程之间也有同一顺序。参见 `packages/durable/test/session-group-commit.test.ts:101–120,170–215`、`packages/durable/src/session/writer.ts:96–143,160–191,227–257`。另一个边界是 storage 调用在已经接收 receipt 后抛错，part 可保持已持久化同时向调用方拒绝，见 writer.ts:269–297。 |

已将修订范围交由各包作者，并通知主报告作者采用相同限定。
