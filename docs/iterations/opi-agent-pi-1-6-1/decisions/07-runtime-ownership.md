# Agent 循环、工具、会话和协议各由谁拥有

Type: grilling

Label: wayfinder:grilling

Status: resolved

Owner: Luiz / Codex

Blocked by: [独立 Agent 的公开兼容边界](01-public-contract.md) · [工具和模型共用的 Schema 由谁维护](05-schema-owner.md)

## Question

以普通 Rust 消费者和现有 coding-agent 的调用链为依据，哪些接口属于 Agent Core，哪些交给宿主？如何拆分内部模块并迁移产品调用？

建议 crate root 保留 Agent、低层循环、工具、事件与 hook；私有模块按请求准备、轮次收尾、工具预检/调度/写回、队列和取消组织。逐一比较 finishTurn、两种队列与订阅屏障。会话 JSONL、压缩和命令 RPC 按产品调用决定去向。Pi streamProxy 是模型 HTTP 客户端，opi StreamingProxy 是 SDK 命令 JSONL 桥，两者单独验收。

[crates/opi-agent/src/lib.rs](../../../../crates/opi-agent/src/lib.rs) · [crates/opi-agent/src/agent_loop.rs:1098](../../../../crates/opi-agent/src/agent_loop.rs#L1098) · [crates/opi-agent/src/streaming_proxy.rs:7](../../../../crates/opi-agent/src/streaming_proxy.rs#L7) · [crates/opi-coding-agent/src/compaction.rs:483](../../../../crates/opi-coding-agent/src/compaction.rs#L483) · [Pi packages/agent/src/index.ts](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/agent/src/index.ts) · [Pi packages/agent/README.md:124](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/agent/README.md#L124) · [Pi packages/agent/src/proxy.ts:148](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/agent/src/proxy.ts#L148)

### 请求执行的首个设计分歧

Pi 的 finishTurn 在 tool results 就绪之后、turn_end 之前运行，可以只靠已有上下文发起下一次请求。opi 的 should_stop_after_turn 在 TurnEnd 后运行，产品的压缩协调还会观察请求准备与提交。建议分别定义宿主可以改变下一请求的时点、观察者看到 TurnEnd 的时点及取消边界，再讨论内部文件布局。另须区分 Pi 无参数 continue() 和 opi 追加新输入的 continue_(text)。[Pi 周期](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/agent/README.md#L124) · [Rust 循环](../../../../crates/opi-agent/src/agent_loop.rs#L1453) · [Rust 入口](../../../../crates/opi-agent/src/agent.rs#L730)

### 供讨论的 Rust 文件布局

```text
src/lib.rs                   稳定导出及最小 rustdoc 用例
src/agent.rs                 持久的内存状态、订阅和运行控制
src/agent_loop/mod.rs        低层 prompt/continue 和轮次调度
src/agent_loop/request.rs    请求准备、提交与收尾决策
src/agent_loop/tools.rs      批次预检、并行调度、事件和历史写回
src/tool/                    工具合同、注册代际、最终参数的授权
src/event.rs                 用户订阅的事件类型
src/hooks.rs                 宿主可插入的生命周期操作
```

这些为候选私有边界；对外路径由公开兼容票决定。session/compaction、SDK command RPC、扩展和现有 JSONL 桥已有调用方，先让当前产品调用通过等行为测试，再按责任归入宿主或留下独立模块。新建层级本身不计验收进度。

## Answer

维护者于 2026-11-27 确认，Agent Core 拥有内存消息历史、两种队列、流式模型调用、轮次、订阅、取消和工具调度。宿主提供授权策略，核心以工具实际执行的参数申请授权，拒绝后执行次数为零。产品负责会话文件与恢复、压缩策略、命令 RPC 和对应的 JSONL 传输。核心暴露请求准备和轮次收尾等挂接点，外部应用可以全程使用内存状态。迁移时以旧会话样本、产品的压缩与 RPC 测试覆盖现有调用者，并在迁移说明中给出原公开路径的去向。Pi README 的模型 HTTP 代理属于独立接入范围，另有自己的协议验收。[opi 会话调用](../../../../crates/opi-coding-agent/src/session_cli.rs#L151) · [opi 压缩调用](../../../../crates/opi-coding-agent/src/compaction.rs#L483) · [opi RPC 调用](../../../../crates/opi-coding-agent/src/rpc.rs#L79) · [Pi 模型代理](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/agent/README.md#L522)

Pi 1.6.1 的公开事件顺序、收尾和继续语义以及高层订阅完成时点，作为 Agent 重构的验收标准。高层 Agent、低层循环与产品适配分别取证。表中为实施阶段要运行的场景。

| 可观察的行为 | 验收场景 |
|---|---|
| 工具完成与历史写回 | 用两道同步信号控制工具 A、B。模型依次发出 A、B，保持 A 阻塞，让 B 完成。此时订阅者已能观察到 B 的完成事件。释放 A 后，完成事件顺序为 B、A，工具结果消息、轮次结果和下一次模型收到的历史均为 A、B。opi 当前的 `join_all` 等待整批结束，现有测试显式预期完成事件按调用顺序发送。迁移时更新这条断言，保留源顺序与拒绝执行的断言。[Pi 顺序断言](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/agent/test/agent-loop.test.ts#L809) · [Rust 批次收集](../../../../crates/opi-agent/src/agent_loop.rs#L1098) · [Rust 顺序断言](../../../../crates/opi-agent/tests/agent_loop_semantics.rs#L1621) |
| 收尾与继续 | 工具结果进入上下文后调用 `finishTurn`，随后发出 `turn_end`。正常轮次在无自然后续请求时可由收尾决定追加一次仅含已有上下文的请求。错误和中止仍结束运行。独立的无参数继续入口可以从已有用户消息或工具结果恢复，另测空历史、末条为 assistant 时的队列优先级。迁移现有 `continue_(text)` 调用时保留追加用户文本的意图。[Pi 轮次](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/agent/src/agent-loop.ts#L295) · [Pi 继续入口](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/agent/src/agent.ts#L393) · [Rust 继续入口](../../../../crates/opi-agent/src/agent.rs#L730) |
| 订阅者与观察流 | 高层 Agent 按订阅顺序等待异步处理，包括最后一次 `agent_end`，再将运行报告为空闲。低层事件流保持产出顺序，消费者可自行异步处理。两条路径分别用暂停的监听器检验。[Pi 高层订阅](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/agent/README.md#L200) · [Pi 低层事件流](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/agent/README.md#L567) |
