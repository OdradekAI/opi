# CodeMode 脚本执行与产品接入

Status: draft

Owner: Luiz

Baseline: Pi 1.6.1 `ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe`。

## 目标

让编码代理可选启用 `codemode` 工具。脚本可以调用宿主授权的工具和模型操作，输出有序文本
与图像，并在失败或取消后释放执行资源。独立 Agent 与 AI、Schema、Telemetry 由各 crate 的公开契约和集成测试负责。

## 拟定的职责

建议用一个 `opi-codemode` crate 管理 JavaScript 执行、宿主函数调用、资源限额、输出和取消。
由 `opi-coding-agent` 提供会话适配，复用 `CodingHarness` 的模型选择及凭据，负责子调用状态、
附件交付和用量归集。Pi 的产品、Durable 和 p2 分别使用沙箱库，Rust 首批消费者是编码代理。
持久化重放随对应 Rust 消费者另行验证。

## 首批验收

先确认运行时和隔离方式，再从两端实际的脚本工具入口用同一回环对端运行成功、错误和取消。
核对分类与图像的请求、子调用状态和事件、显示与未显示的图像、会话用量，以及取消后的
脚本完成、子调用停止和执行器退出。底层模型输入和计费基线由对应的 opi-ai 测试覆盖。
