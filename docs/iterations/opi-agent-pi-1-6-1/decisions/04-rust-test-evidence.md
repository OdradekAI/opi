# Cargo 和成熟 Rust 库如何分隔公开行为、协议与私有测试

Type: research

Label: wayfinder:research

Status: resolved

Owner: Luiz / Codex

Blocked by: —

## Question

哪些已验证的 Cargo、Tokio 和 reqwest 测试做法适合本仓？说明可借鉴的结构及适用条件，并与现有 target 和夹具所有者核对。

单独编译的公共目标、受控本地服务、feature 门控、共享 setup 和发布包仓外消费者各能证明什么？记录项目版本、源码路径及可跳转证据。

[crates/opi-ai/tests/README.md](../../../../crates/opi-ai/tests/README.md) · [crates/opi-ai/tests/targets.tsv](../../../../crates/opi-ai/tests/targets.tsv) · [scripts/pi-sdk-conformance/README.md](../../../../scripts/pi-sdk-conformance/README.md)

## Answer

Cargo 把每个 integration target 编译成一个独立的调用方，它可访问公共接口，也能使用 dev-dependencies；这一区别解释了为什么 crate 内测试和随包示例仍各需一层。多个共享 feature、运行成本和 fixture 的用例可以归在一个 target 的子模块，而需要单独 feature、进程或宿主的场景值得保留独立入口。[Cargo 的测试目标](https://doc.rust-lang.org/cargo/reference/cargo-targets.html#integration-tests)

- Tokio 1.48.0 的 semaphore 测试只从公共 API 取得一个许可，观察第二次获取失败，释放再获取成功。文件受 sync feature 控制，依赖异步宿主的用例另受 full 控制。可借用这个做法验证 Agent 取消后何时可开始下一轮。[Tokio 测试](https://github.com/tokio-rs/tokio/blob/556820ff84030b37e74e11b86b7733f5795770ea/tokio/tests/sync_semaphore.rs#L17)
- reqwest 0.12.24 让本地服务接受重定向链上的每一跳，再以公开客户端检查最终 URL。这样可以区分相同最终输出下不同的请求行为。Pi provider 测试可用同一方法分别记录发送的请求、重试和向观察者通知的响应。[reqwest 用例](https://github.com/seanmonstar/reqwest/blob/b126ca49da7897e5d676639cdbf67a0f6838b586/tests/redirect.rs#L81) · [本地测试服务](https://github.com/seanmonstar/reqwest/blob/b126ca49da7897e5d676639cdbf67a0f6838b586/tests/support/server.rs#L54)
- opi-ai 当前的 124 个目标已有 34 个公共契约、44 个 wire、28 个组装和 18 个 feature profile；16 个共享 helper 有 60 条目标依赖。迁移已有用例时保留归属和 runner 选择。需要发布给普通开发者的承诺，用仓外消费者从实际 Cargo 包执行随包示例来证明。[目标目录](../../../../crates/opi-ai/tests/targets.tsv) · [夹具归属](../../../../crates/opi-ai/tests/support/OWNERS.tsv) · [发布包示例脚本](../../../../scripts/pi-sdk-conformance/run_readme_examples.py)
- 对 Agent 的并行工具，用同步屏障阻塞 A、允许 B 返回。在有界等待内从公开事件流取得 B 的结束通知后才释放 A。分别断言事件 B、A 各一次，消息历史和 turn_end.toolResults 均为 A、B。这样还可以捕获积压到整批完成才发通知的实现。[Pi 的两个顺序](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/agent/test/agent-loop.test.ts#L790) · [现有 Rust 断言](../../../../crates/opi-agent/tests/agent_loop_semantics.rs#L1621)

研究已核对源码、既有测试和目标清单。是否按上述组织合并或移动某个目标，由后续测试归属票决定。
