# agent · 一轮模型请求怎样变成可观察事件

固定源码 `ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe`，包版本 1.6.1。文中行号从 1 开始，以 Pi 源码根为准。

默认编码代理在 `packages/coding-agent/src/core/sdk.ts:403` 实例化 `Agent`。`packages/agent/src/index.ts:1–5` 同时公开状态包装器、低层循环、代理传输、类型和设置默认流的入口。调用方可以直接使用低层事件流或提供异步事件接收函数。包依赖 pi-ai 与 pi-schema；provider 实例由宿主传入。`src/stream-fn.ts:11–20` 对旧调用者使用模块级 fallback，缺失则抛错。

## 状态和轮次

`packages/agent/src/agent.ts:83–111,238–275` 将初始 prompt 和工具变为首条 system 消息，已有首条 system 时保留它。设置 messages/tools 会浅复制数组。每次运行同步占有 activeRun，含 Promise、resolve、AbortController。steering 与 follow-up 分开排队，默认每次选一项；前者可插入后续工具轮，后者在否则将停止时才取。模型缺省为占位对象、thinking 为 off、transport 为 auto、工具默认并行。忙时再次 prompt、continue 或 reset 均有错误，reset 保留重放所得 system 基线。见 `agent.ts:338–420,517–539`。

`src/agent-loop.ts:111–159,172–329,342–383,397–419` 先发 agent_start、turn_start 与输入消息对。每次请求前重放系统消息求出可执行工具差集，替换末条待处理 system 上的声明或插入一条 system；先 transformContext，再 convertToLlm，最后 normalizeContext 并以本次 provider 解析 key。prepareNextTurn 可更新模型/上下文；在尚无待送 steering 时准备后再查一次。prepareRequest 发生在待处理消息接纳之后。本轮错误或 aborted 会调用 finishTurn，发 turn_end、agent_end 后退出；正常轮 finishTurn 的 end 决策在轮末队列轮询之前生效，continue 在没有工具或排队输入延续时增加一次纯上下文请求。

## 工具、并发和收尾

`src/agent-loop.ts:267–306,488–532,592–659` 中，length 截断作用于同一消息中的所有工具，即使一项参数表面完整也生成 isError 工具结果。普通批只要有一个工具声明 sequential 就串行；并行批逐项完成参数准备，即时错误在该项发出 end，可能早于下一项 start；通过预检的工具随后并行执行。tool_execution_end 按结束先后，toolResult 消息在整个批完成后回到模型给出的顺序。仅非空批的所有结果均为 terminate=true 时批自身请求结束。独立调用 runToolCall 经过相同的准备、校验、before、execute、after 阶段，但调用方负责事件和会话记录。见 `src/agent-loop.ts:690–779,804–821,824–913`。工具 settle 时先关掉更新窗口，再等已经发出的异步更新。durationMs 测量 execute 并取整，排除 hook。

`agent.ts:542–622` 将运行内抛错折为 assistant 失败消息及成对轮次事件。收束期发 agent_end 后，按注册顺序等待所有监听器，最后才令 idle Promise 兑现并释放 activeRun。测试中的慢监听器与故意倒序结束的并行工具分别钉住这两处顺序。参见 `packages/agent/test/agent.test.ts:362,400` 和 `packages/agent/test/agent-loop.test.ts:509,790–812`。

## 代理协议与兼容性

可选 streamProxy 将 model/context 及白名单选项发给 /api/stream，HTTP 失败、丢失终帧与用户中止各有语义。`src/proxy.ts:148–251` 增量解 UTF-8，以 LF 切分，仅识别以 `data: ` 开头的行，EOF 时 flush 剩余文本；合法无 LF 终帧仍处理。没有终帧时返回部分消息和固定错误。`test/proxy.test.ts:78–119` 有这两个相邻反例。

Rust 接口应分别暴露工具结束、结果写入、轮结束和运行空闲。生存期以每轮 AbortSignal 及监听器等待为边界。契约为 `agent.tools.order`、`agent.tools.truncated`、`agent.run.settlement`、`agent.proxy.eof`。1.6.0 的中止中途漏 toolResult 修复可对照 CHANGELOG:9–13 和 prepareToolCall 的提前返回。包内六个运行文件及 faux 端到端用例均已逐文件阅读。大篇单元测试的剩余分支和生产 provider 部署仍未核验。

`src/proxy.ts:261–397` 将 delta 按 contentIndex 写进同一条可变 partial 消息。工具终帧将服务端 toolCall 字段合入已创建的工具块，保留仅出现在终帧的 namespace。相应开始块缺失时，delta/end 分支可忽略；未知事件记录警告后跳过。`test/proxy.test.ts:31–76,120–170` 的 fixture 分别覆盖终帧独有字段与大量小片段组装。

`src/types.ts:76–91,423–445` 区分模型可读 content、UI/details 与机器用 structuredContent，isError 可保留后两者。afterToolCall 替换 content 却不给新 structuredContent 时去除旧值。beforeToolCall 可原地修改已经校验的 args，execute 直接接收；同版测试把字符串改成数字 123 并观察到数字。见 `test/agent-loop.test.ts:581–640` 与 `agent.tools.hook-arguments`。Durable 的 beforeTool 回调后会再次按 schema 检查，这一点应在两个宿主中分别建模。agent README 的默认过滤简写列三个角色，实际实现还保留 system。见 `README.md:43–50`、`src/agent.ts:39–46`。
