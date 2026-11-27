# telemetry · 显式上下文和回调的时间边界

固定源码 `ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe`，包版本 1.6.1。文中行号从 1 开始，以 Pi 源码根为准。

`packages/telemetry/README.md:5–15` 将 scope、propagation、metrics 与导出后端的责任分开。包根暴露 schema 声明、类型、共享 NOOP 与内存参考实现；另有 render 和 testing 子路径。Durable 宿主未注入时采用 NOOP 上下文，pi-ai 的模型请求通过 observeModelRequest 取上下文。`packages/durable/src/harness/harness.ts:223`、`packages/ai/src/models.ts:929–946`。

## 适配器和状态

`packages/telemetry/src/noop.ts:4–37` 仍调用业务回调，返回它的结果；在首次 await 前已经进入。上下嵌套都使用同一冻结 span，metrics/propagation 是共享对象，inject 返回 undefined，extract 返回根。同步 throw 与返回拒绝的 Promise 都保留原错误对象。测试 `test/telemetry.test.ts:138–171`，契约 `telemetry.noop.admission`。Rust 若仅在 Future 首次 poll 时调用回调，未 await 的调用行为就有可见差异。

`src/memory.ts:213–276` 先记录 span 再执行回调，成功或失败都在 finally 标 settled 和记录结束顺序。回调抛错时只在未显式 setStatus 的情况下写入 error，再原样抛出。已经结束的本地句柄忽略迟到的属性、事件与 link；直接从旧 span 创建的 child 走 inert 路径。carrier 注入是分离副本，已 settle 的 span 仍可传播身份；独立 extract 的父上下文是另一种句柄。见 `src/memory.ts:332–353`。

`src/memory.ts:368–436` 的存储查询仅投影 settled span，返回属性、事件与 links 的副本。findTraces 按最早已收录 span 的时间倒序、traceId 破平；属性过滤要求全部条件在同一个 span 上成立。游标纳入时间和 traceId，默认页长 20。findMetrics 的内存参考实现以 10 秒时间桶表示原始测量，每条 count=1、min=max=sum=value；不能从这些行推定数据库已聚合。见 `src/memory.ts:295–305,439–459`。

## 规划与缺口

1.4.0 CHANGELOG:27–30 对适配器输入的类型前提及 links 提出兼容边界；1.5.1 的时钟精度及终端转义属不同可观察面，当前包版本沿用这些历史说明。本包 20 个文件均已阅读。共享一致性 suite 为每个用例建立独立且可释放的 fixture。可选传播和可选 metrics 没有提供时，对应用例略过；通过其他用例并不能证明适配器支持这些能力。原位开始调用、状态、过期句柄、分离副本、独立进程的 carrier 及存储可见性各有不同观察点。见 `src/testing/conformance.ts:48–108,213–231,268–307,332–355`、`test/store-conformance.ts:22–54`。未完成的 span 可以出现在 getSpans 快照；findTraces 仅收录完成项。`telemetry.store.visibility` 对照主动 setStatus(ok) 后抛错的独立结果。

`src/render.ts:28–71` 稳定排序同开始时间的同级条目，缺失父节点的条目成为根，links 只打印目标，父事件早于子节点输出。控制字符在显示名称、错误及属性键处转义，属性值由 JSON.stringify 编码。`test/render.test.ts:119–127` 的同时间根与兄弟直接固定输出字节，见 `telemetry.render.order`。`src/metrics.ts:37–41` 定义 counter、upDownCounter 和 histogram。参考实现的 getMetrics 保存逐条记录，存储查询另行投影。外部 Chord SQLite 适配器的事务/导出行为应在其所属包核验。

**文档差异。** `README.md:458,462` 示例从 pi-agent-core 导入 AGENT_TELEMETRY_SCHEMAS，此名在该版 packages 中仅出现于上述 README。agent 根入口和六个实现文件均未导出该符号。复刻时应按实际包根确定公开面，再以宿主调用点确定集成。
