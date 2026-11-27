# durable · 持久任务宿主与提交可见性

固定源码 `ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe`，包版本 1.6.1。文中行号从 1 开始，以 Pi 源码根为准。

该包提供基于存储的 Session 和 Harness，包含会话、条目、文档、任务、信号和扩展 registry。包根导出和 package.json 的子路径区分宿主接口与存储、图像、环境适配器。SQLite/Node、Cloudflare、IndexedDB、JSONL、内存与 Store 有各自条件。默认编码代理的 SDK 构造 agent-core 的 Agent，而 P2 worker 调用 DurableHarness.open。参见 `packages/coding-agent/src/core/sdk.ts:403`、`apps/p2/src/runtime/worker.ts:759`。

`packages/durable/src/harness/harness.ts:608–632` 在启动前检查 AbortSignal，再快照 registry 检查所有内置 task id；缺项直接拒绝。建立实例后若打开任务失败，以去除 abort signal 的 context 清理实例并重抛原始错误。重试、配置、生成、压缩及任务权限属于 Harness 层，底层 Session 提供读取/提交边界。

## 写入、取消与部分失败

`packages/durable/src/session/writer.ts:82–158` 逐项接纳逻辑提交，保存每个写入键的最新未发布项和 gate；首次即发送，后续入队者可合并成下一次物理存储调用。无 writes 的内存项随前序项按次序发布。物理调用仅发送带 writes 的项，收集各自 receipt/seq，并去掉已接纳操作的 AbortSignal。不同键回调可提前运行；触及未发布的键时等待 gate，无法按键定位的读取要等待 writer.drained。见 `src/session/session.ts:431` 和 `writer.ts:160–191`。

`writer.ts:215–305` 区分存储拒绝、已收到部分收据后抛错、内存采用失败及监听器异常。正常路径按接纳顺序逐项应用存储缓存、发布、完成 Promise。组内两项之间让出一次 macrotask，上一项唤醒的等待者先获得执行机会。存储抛错但已经拿到 seq 的项仍可能已发布并向调用者拒绝；不能以 Promise rejected 推出写入没有发生。后续排队项在 Session 失败后拒绝。打开每个 gate 并按最新写入者身份移除键，避免旧写入误释放后来的冲突者。清理见 `writer.ts:308–361`。

## 静态测试与规划

`test/session-group-commit.test.ts:170–215` 在同一个 Session 内的三个 ConversationId 中观察最后两次物理调用的批大小为 1 和 2，各自具有独立递增序号，b/c 回调完成先于其 commit Promise；泄露的未发布 entry ID 在提交成功前不可读。对应 `durable.storage.group-order`。物理事务合并时仍要保留每个逻辑提交的时序与身份。

`docs/group-commit.md:3–47` 保留早期设计状态、基准硬件与建模推断。批处理机制已接入 Session/Writer，指定的吞吐数字没有在当前环境重测。`docs/suspendable/spec.md:952–961` 明确记载 beforeRequest 的可睡眠 gate 推迟、停驻 codemode VM 另作；不能由已导出的 HookTask 推断它们已全数实现。重启后的任务认领、逐种 storage 的前缀持久性、storage 崩溃恢复、fork 和 checkpoint 兼容、跨宿主调度仍待逐条核验。

## 工具的重启边界

`src/harness/tool.ts:170–208,520–536` 先用 prepare 与 schema 检查，再调用 beforeTool；该 hook 可阻止、提出睡眠或替换参数。正常路径会再次验证，删除可选的 undefined 字段后，将最终参数和 replay 策略持久化，继而执行工具。未指定策略时保存 unsafe。恢复至 execute checkpoint 仅在已存和当前登记均为 safe 时重跑，其他情况按已留存槽位结算中断。见 `src/harness/tool.ts:236–267,365–381`。

`test/harness-tools-recovery.test.ts:90–134` 用同一 SQLite 文件关闭重开。挂起工具已记录 “run 1” 及 details，原 submission 最后为 done，工具计数始终为 1，工具结果为 isError=true 且保留 details.run=1。submission 的完成与每项工具的成功是独立判断。见 `durable.tools.recovery`。
