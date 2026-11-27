# 开发者照着 README 接入的最小完整路径

Type: grilling

Label: wayfinder:grilling

Status: resolved

Owner: Luiz / Codex

Blocked by: [独立接入与完整复刻如何分别验收](02-acceptance-scope.md) · [Agent 循环、工具、会话和协议各由谁拥有](07-runtime-ownership.md)

## Question

外部应用从空 Cargo 项目到收到首个 delta 需要哪些依赖、类型和调用？常见任务、工具授权、取消、失败与低层继续执行分别放在哪级示例？

以配置模型、构造 Agent、订阅、prompt 为第一例。以注册工具、执行工具、收到结果为第二例。核对哪些 Rust 依赖要让消费者显式声明，默认 features 是否引入全部适配器。建议同时把中英文 README 示例放进仓外发布包验证，采用确定性 provider 或本地端点重播。已有 README runner 覆盖 opi-ai。

[crates/opi-agent/src/agent.rs:581](../../../../crates/opi-agent/src/agent.rs#L581) · [crates/opi-agent/tests/sdk_embedding.rs](../../../../crates/opi-agent/tests/sdk_embedding.rs) · [scripts/pi-sdk-conformance/run_readme_examples.py](../../../../scripts/pi-sdk-conformance/run_readme_examples.py) · [Pi packages/agent/README.md:11](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/agent/README.md#L11) · [Pi packages/agent/README.md:456](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/agent/README.md#L456) · [Pi packages/agent/README.md:534](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/agent/README.md#L534)

### 首次接入的可观察结果

| 步骤 | 空白 Cargo 项目的开发者应该看到什么 |
|---|---|
| 配置 | 文档写明直接依赖、运行时与 provider feature；不用产品 CLI 的配置文件也能构造并选择模型。 |
| 首次响应 | 从仓外调用公开构造入口，订阅一次，执行 prompt，按顺序取得 text delta 和终态；示例还说明如何解除订阅、取消及等待收尾。 |
| 注册工具 | 用一个带整数形参的工具发送调用；注册、校验、授权、执行和 toolResult 各有可观察结果，授权拒绝时执行计数为零。 |
| 进阶 | 分开演示无新用户输入的继续、工具批次、低层循环、模型流代理。保留已有 Opi SDK 命令桥示例的协议名称。 |

优先使无工具的首次响应无需调用者了解产品配置、持久化或工具授权的构造细节。真实供应商示例给出最小配置，自动验收用离线可重复的同形输入。

### 首例的选择

Pi 的首例从 AI 包注册 provider、选择模型，再交给 Agent 订阅文本增量并发出提示。它内置了普通消息的模型转换。opi 0.8.4 的 `Agent::new` 接受八个参数，其中包括工具注册列表、授权器和 hooks；两份 Agent README 目前只有安装命令和流程图，仓内嵌入测试还要自行实现消息转换。[Pi 首例](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/agent/README.md#L11) · [Pi 默认转换](https://github.com/earendil-works/pi/blob/ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe/packages/agent/src/agent.ts#L242) · [当前 Rust 构造器](../../../../crates/opi-agent/src/agent.rs#L581) · [Rust 嵌入测试](../../../../crates/opi-agent/tests/sdk_embedding.rs#L65)

## Answer

维护者于 2026-11-27 确认，中英文 README 和仓外验收共用两个可运行示例。首例由应用显式依赖 `opi-agent`、`opi-ai` 和所用的 Tokio 运行时。在 `opi-ai` 配置 provider、选择模型，经简化的公开入口创建无工具 Agent，订阅文本增量并调用 prompt。核心为标准消息提供默认转换，自定义消息的应用可替换它。第二例引入工具注册和显式授权。具体 Rust 函数签名在实施时以这两个示例验证。

随包中英文说明给出等价可运行的 `Cargo.toml` 和代码，并区分发布版本与本地开发版本。仓外测试从实际打包的 crate 构造依赖图，通过受控本地端点驱动与首例相同的 provider 路径，断言收到文本增量和正常终态。第二例核对工具结果进入了下一次模型请求，另跑一次拒绝授权。按示例实际声明和解析的 features 记录依赖，当前 `opi-agent` 的传递边会启用 `opi-ai` 默认 features；宣称单 provider 构建前须用仓外依赖图验证。[Agent 依赖](../../../../crates/opi-agent/Cargo.toml#L13) · [AI 默认 features](../../../../crates/opi-ai/Cargo.toml#L15) · [已有 AI 发布包验证](../../../../scripts/pi-sdk-conformance/run_readme_examples.py#L56)
