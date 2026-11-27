# 设计主张、历史和标签实现

固定对象 `ef4a1cfcca62`。353 份本地资料的路径、字节身份与已读范围分别在 [本地索引](documentation-index.md) 和 [审读记录](documentation-reading.json)。大量文档位于开发指南、实验 slice、测试 fixture 或历史 handoff；它们的时间、适用宿主和导出路径决定哪些主张可作为兼容要求。

| 方向 | 当前证据与判断 |
|---|---|
| D01 · 默认 Agent 与 Durable | 默认 CLI 经 sdk.ts 构造 Agent；p2 worker 另建 DurableHarness。分别有工具执行、持久化及恢复语义。见 [agent](packages/agent.md)、[durable](packages/durable.md)、[p2](units/p2.md)。 |
| D02 · 1.6.1 notices 与决策模型 | 已核对设置迁移、CLI 弹窗 blockedKind、classifier 两类适配器。计费和响应 ID 的保证随具体适配器而异。见 [coding-agent](packages/coding-agent.md)、[ai](packages/ai.md)。 |
| D03 · Chord 分代重载 | 旧工作可在 draining 的代际继续；等待环有独立错误。本地 applyBatch 的实现区分回滚与 divergence 状态。网络备份端到端恢复另需对端证据。见 [Chord](packages/chord.md)。 |
| D04 · Codemode 与 MCP | 分别有 QuickJS worker 生命周期和 HTTP/stdio 客户端生命周期；宿主决定分支 store 和重试。见 [codemode](packages/codemode.md)、[MCP](packages/mcp.md)。 |
| D05 · P2 后继与宿主 | p2 README 的退役预告与 p3 的 headless 实现并存。P2 Mac README 结尾列出的 spike 边界早于本文其他远端页章节。见 [p3](units/p3.md)、[p2-mac](units/p2-mac.md)。 |
| D06 · TUI 状态协议 | OSC 7501 已有编码和测试；官网新讲的 7577 不能从前者推出。见 [TUI](packages/tui.md)、[线上差异](official-docs-audit.md)。 |
| D07 · schema 和 telemetry | 默认、coercion、NOOP 回调时序与公开子入口见 [schema](packages/schema.md) 和 [telemetry](packages/telemetry.md)。示例与实际导出需同时核对。 |
| D08 · env 与 evals | 远程 daemon 的断线恢复受协议边界约束。evals 为 private workspace，计划/统计数据不等于已测量的性能。见 [env](packages/env.md) 和 [evals](packages/evals.md)。 |
| D09 · 发布源码 | GitHub tag 的一般源归档与发行源 tar 内容不同，后者另有生成模型数据。可用本次对照表重新定位。见 [发行证据](evidence/archive-comparison.json)。 |

## 上游 RFC

2026-11-27 依 Pi 根 README 的官方索引发现 9 篇。以下判定针对已抽读的主张。证据含逐页检索时间及响应哈希，RFC 发布状态和实现状态分别判断。[RFC 证据](evidence/rfc-index.json)

- Responses Lite 仍属调查；作者认为当前动态工具需求不必引入该 transport。不能把调查文档列为 1.6.1 已公开协议。 [rfc-0054](https://rfc.earendil.com/rfc/0054)
- 安装锁与独立发行资产在标签中有实现；RFC 中关于旧 shrinkwrap 的现状描述属于提案背景。 [rfc-0047](https://rfc.earendil.com/rfc/0047)
- 首次使用流程的实验性设计；未逐项核清默认 agent 目录、consent 和主题提示分支。 [rfc-0044](https://rfc.earendil.com/rfc/0044)
- 作者希望用环境开关试用未稳定功能；各能力应对照自身入口，不能一概判作实验态。 [rfc-0043](https://rfc.earendil.com/rfc/0043)
- 按 provider 发布模型数据的机制已有固定目录、hydrate 工具与 Nix 消费者；文中旧表的体积/数量只描述当时状态。 [rfc-0039](https://rfc.earendil.com/rfc/0039)
- 区分 opt-in analytics 与版本检测、安装遥测和 provider attribution。标签默认值及 env 优先级另有独立契约。 [rfc-0038](https://rfc.earendil.com/rfc/0038)
- 记录终端复用器协议和设备能力的差异；每种终端和版本仍须实测。 [rfc-0031](https://rfc.earendil.com/rfc/0031)
- 文首已声明由 0038 取代，旧方案不应作为本版遥测要求。 [rfc-0019](https://rfc.earendil.com/rfc/0019)
- 讨论项目许可方向；归档内 LICENSE、第三方 notice 及各数据来源仍分别核对。 [rfc-0015](https://rfc.earendil.com/rfc/0015)
