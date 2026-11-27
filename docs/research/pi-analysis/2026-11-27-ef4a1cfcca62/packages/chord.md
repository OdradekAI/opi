# Chord 对象运行时、重载与存储

快照 `ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe`。根入口自称实验性 v2。它给应用提供跨进程对象的契约、文档、引用、host、link、registry、job 和 store。Node 的 HTTP、worker、plugin、app，以及 web、React、TUI 客户端另有子入口。对象身份含 principal；引用保持对象存活。源码根入口同时为 Durable 暴露标记为 internal 的适配器。见 `packages/chord/README.md:3–30`、`packages/chord/src/index.ts:1–52` 和 `packages/durable/src/storage/store/storage.ts:123`。

## 副本批次何时生效

`applyBatch` 预检每个提交信封的 seq、nextId、writes，再把整批放入 store 的提交队列。调用进入队列以及实际轮到执行时都检查 owner claim 和 divergence。执行时锁住 claims，在同一个 SQLite 事务中检查 seq 连续、分配器单调、逐个应用写入、更新 catalog，可选写入本地 outbox。数据库事务成功后才发布内存 lastSeq、nextId 和 catalog。见 `packages/chord/src/store/apply-batch.ts:24–99` 和 `packages/chord/src/store/store.ts:896–957`。

若第一批次漏了第二个提交，整批回滚后，可以用正确序列重试。若条件写入的记录行数与回放实际效果不同，回滚后当前 store 标为 diverged，后续正确批次也会被拒绝。Rust 需要保留两种错误的后继状态，并在任务从队列醒来时再次检查 claim。原测试 `packages/chord/test/store/apply-batch.test.ts:257–289` 对两种结果均有断言。该证据没有确定重新打开数据库后 divergence 标志的持久性。

## 重载中的旧调用

`OldWork.of` 仅在活跃旧工作计数非零时遍历 context 的调用链；任一代际正在 draining 即判为旧工作。可信链路上的远端旧工作有单独标志。`waitAsOldWork` 收集本地运行代际，在老调用等待新代际时交给 `ReloadCycles` 跟踪。如果目标旧代际仍可服务该契约，继续正常路由。否则依赖图若回到链中仍开放的旧代际，等待立即以 `unavailable/reload_cycle` 失败，错误含依赖链；新建依赖边还会触发重查。见 `packages/chord/src/host/old-work.ts:29–69`、`host/host.ts:1414–1423` 与 `host/reload-cycle.ts:29–97`。Rust 需保留代际、契约指纹、引用的有效期与错误原因；简单替换函数表无法表达这些条件。

## 设计记录的时效

`packages/chord/docs/slices.md:54–57,98–109` 记载旧的纯替换路径已让位给重启受影响对象、让旧工作完成的机制；上述 host 代码支持这里的代际与环检测部分。文档 371–375 把上传、ack、epoch 等完整同步放在后续 Radius 计划。当前存在的 applyBatch 只证明本地回放机制；认定端到端同步协议落地仍需生产调用方和网络恢复证据。352–357 又把“按写入增量维护整页”的优化列作后续方向。第 72 行的历史“未提交”不能用来判断 release 是否携带 admission 实现。

全包尚需逐项复核 contracts 的版本协商与双 codec、远端引用和窗口、reload 的其他失败分支、SQLite 导入迁移、HTTP/worker/surface 生命周期、教程及其他 slice 的兑现情况。
