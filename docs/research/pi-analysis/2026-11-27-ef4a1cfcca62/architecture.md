# 运行架构与状态归属

Pi `ef4a1cfcca62`。下面的调用图来自本版入口。公开 npm 包之间的直接依赖另列在 [依赖表](dependencies.md)，manifest、运行/构建单元和所属报告见 [单元清单](evidence/units.json)。

```mermaid
flowchart LR
    CLI["pi / rpc-entry"] --> R["AgentSessionRuntime"]
    SDK["SDK createAgentSession"] --> S["AgentSession"]
    R --> S
    S --> A["Agent · provider 轮次和工具批次"]
    S --> J["SessionManager · JSONL 树"]
    A --> AI["pi-ai · stream / classify"]
    S --> EX["扩展宿主"]
    EX --> CM["QuickJS codemode"]
    EX --> MC["MCP client"]
    R --> UI["TUI / print / JSON / RPC"]
    P2["p2 server"] --> H["Chord host 与 store"]
    P2 --> W["p2 session worker"]
    W --> DU["DurableHarness"]
    DU --> AI
    P3["p3 server / supervisor"] --> H
    P3 --> PW["p3 worker · 分会话 SQLite"]
    MAC["P2Mac / WKWebView"] --> P2
```

## 默认 CLI 与 SDK

1. CLI 解析模式和资源选项，选定工作目录、会话与信任决定，设置模型服务并装配资源。CLI 注入四个内置工厂。RPC 与 print/JSON 的 stdout 是外部接口，启动错误单走 stderr；交互模式持有终端状态。打印模式面对管道时可成为隐式默认。[模式装配](packages/coding-agent.md)
2. SDK 从显式选项、服务及会话投影构建 Agent。一次请求从当前分支的 system / user / assistant / toolResult 等消息计算真正送给 provider 的上下文。返回流驱动事件；同一并行工具批的“哪个先完成”和“结果如何写回消息历史”是两个顺序。beforeToolCall 后的参数校验在普通 Agent 与 Durable 的策略不同。[Agent](packages/agent.md) · [AI](packages/ai.md)
3. CLI 多轮会话的持久事实是带 id/parentId 的记录，leaf 决定活动分支；context_edit 改变模型所见，原历史仍可用。首个 user/assistant 触发新会话文件的独占创建。工具可见的输出、stdout 写入、会话提交、agent_end、事件监听器的异步收尾都可能分开观察。不能只测最终回答字符串。[会话与 RPC](packages/coding-agent.md) · [行为契约](behavior-contracts.md)
4. 在 codemode 中，临时 JS 状态、会话里的 store 写入和通过工具产生的外部副作用各有提交时点。MCP 的工具清单与调用又经过 stdio 或 HTTP 连接，是否重放取决于操作、错误与会话有效性。[Codemode](packages/codemode.md) · [MCP](packages/mcp.md)

## 独立宿主的运行时

| 入口及单元 | 所有者、持久化和主要失败面 | 证据 |
|---|---|---|
| p2 server 与插件、语音服务 | 主进程持有服务锁和全局 SQLite；会话 worker 运行 Durable；浏览器/TUI 通过 Chord 取得能力；语音以 Python 独立运行。 | [p2](units/p2.md) |
| p2-mac | AppKit 负责本机 server 所有权，WKWebView 有独立页面存储与 origin 判定；远端 cookie 续租可单独失败。 | [p2-mac](units/p2-mac.md) |
| p3、server、supervisor 与 worker | 一个数据目录对应一台逻辑 Pi；server 与 supervisor 各有锁。worker 写本会话数据库，向 server 通知 idle 的时点早于正常的最终 close。 | [p3](units/p3.md) |
| Chord、Durable、env daemon | Chord 负责对象身份、代际与持久化；Durable 负责可恢复会话工作；远端环境用各自 session ID 和二进制帧关联操作。 | [Chord](packages/chord.md) · [Durable](packages/durable.md) · [env](packages/env.md) |
| schema 与 telemetry | 校验/强制转换、错误及格式入口由 schema 持有。telemetry 的 NOOP 仍执行调用方回调，影响启动顺序。 | [schema](packages/schema.md) · [telemetry](packages/telemetry.md) |
| TUI 与 native addons | Node 终端、主屏/替代屏、输入解码、焦点和平台剪贴板各有所有者与退出职责。 | [TUI](packages/tui.md) |
| evals、嵌套示例、CI/Nix/开发目录 | evals 需宿主、容器与配对评分；示例和 fixtures 的 package.json 不自动进入发布集合。 | [evals](packages/evals.md) · [构建单元](units/build.md) |

## 失败与恢复的观察点

对流式 API，记录 provider 返回、adapter 的终止事件、CLI 写出的帧和 stderr；对工具，记录启动、取消请求、真正结束和持久结果。对 Durable 写入，用阻塞存储观察事务回调完成、持久提交和外部可见的次序。对 p3，把 worker 的 IPC 通知与子进程 exit 分开。在 TUI 上还应检查应用退出后的终端状态。每个链路的输入与期望见 [差分验收](conformance.md)。

## 公开入口如何定位

[公开 API 索引](evidence/public-api-index.json) 将 12 个包与 p3 的 82 条 manifest 规则展开为 252 个入口。共有 3,955 个逐入口符号，同一声明可被多个入口再次导出。要判断调用的副作用，从声明行继续追到包报告、实际调用方和差分案例。五个聊天 API 对工具声明、思考内容、用量和结束事件的转换另见 [适配器对照](units/ai-adapters.md)。
