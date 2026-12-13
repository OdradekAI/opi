# opi-agent

[English](README.md) · [opi 工作区](../../README.zh.md)

在 Rust 应用里嵌入一个能对话、也能调用工具的 Agent。从 [opi-ai](../opi-ai/README.zh.md) 选择模型，订阅流式回复，再注册应用允许执行的工具。Agent 在内存中保存对话，并把工具结果发回给模型。

## 快速开始

使用 Rust 1.97 或更高版本。在终端中设置 `ANTHROPIC_API_KEY`，然后从当前源码仓库根目录运行示例。

```sh
cargo run -p opi-agent --example stream_text
```

终端会逐段显示回复，最后打印 `Agent finished`。示例已注册内置供应商。如果应用已经有注册好模型的 `Models`，可以这样发起对话并订阅文本增量。

```rust
use std::io::{self, Write};
use std::sync::Arc;
use opi_agent::{Agent, AgentError, AgentEvent};
use opi_ai::{AssistantStreamEvent, Models};

async fn ask(models: Arc<Models>) -> Result<(), AgentError> {
    let mut agent = Agent::for_model(models, "anthropic:claude-sonnet-4-5")?;
    let listener = agent.subscribe(Box::new(|event| {
        if let AgentEvent::MessageUpdate { assistant_event, .. } = event
            && let AssistantStreamEvent::TextDelta { delta, .. } = assistant_event.as_ref()
        {
            print!("{delta}");
            io::stdout().flush().expect("flush streamed text");
        }
    }));
    let result = agent.prompt("Count from one to three.").await;
    listener.unsubscribe();
    result.into_execution_result()?;
    Ok(())
}
```

### 接入自己的项目

在 `opi` 仓库的同级目录运行 `cargo new my-agent`。用下面的清单替换新项目的 `Cargo.toml`，并把后面的补丁表追加到同一文件。当前源码和已发布的包都标记为 `0.8.4`。这里的 `Agent::for_model` 来自当前源码，已发布版本使用可配置的 `Agent::new` 构造器。

```toml
[package]
name = "opi-agent-stream-text"
version = "0.1.0"
edition = "2024"

[dependencies]
opi-agent = "=0.8.4"
opi-ai = "=0.8.4"
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

```toml
[patch.crates-io]
opi-agent = { path = "../opi/crates/opi-agent" }
opi-ai = { path = "../opi/crates/opi-ai" }
opi-telemetry = { path = "../opi/crates/opi-telemetry" }
```

把 [stream_text.rs](examples/stream_text.rs) 复制为 `src/main.rs`，在新项目中运行 `cargo run`。如果源码仓库位于其他目录，请调整表里的三个路径。示例使用默认的供应商和模型目录。其他模型与凭据的配置见[供应商接入指南](../opi-ai/docs/provider-auth.zh.md)。

## 注册工具并决定是否执行

[工具授权示例](examples/authorized_tool.rs) 请模型调用 `double`，计算 21 的两倍。示例声明了一个整数参数，并把授权决定交给应用实现的 `ToolAuthorizer`。使用同一个供应商密钥运行下面两条命令。

```sh
cargo run -p opi-agent --example authorized_tool -- --allow
cargo run -p opi-agent --example authorized_tool -- --deny
```

模型请求 `double` 时，允许执行会把结果 `42` 送入下一轮模型请求。拒绝时模型会收到错误结果，执行次数为零。要在第二个应用里尝试，使用下面的清单，追加前面同一份补丁表，再把示例复制为 `src/main.rs`。运行 `cargo run -- --allow` 或 `cargo run -- --deny` 即可。

```toml
[package]
name = "opi-agent-authorized-tool"
version = "0.1.0"
edition = "2024"

[dependencies]
opi-agent = "=0.8.4"
opi-ai = "=0.8.4"
serde_json = "1"
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
tokio-util = "0.7"
```

为处理函数实现 `Tool`，用 JSON Schema 描述参数，通过 `Agent::set_tools` 一起注册工具及其可信身份。Agent 收齐并校验**最终参数**，再向应用请求授权。处理函数收到的就是应用批准的那份归一化参数。[Schema 使用手册](../opi-ai/src/schema/README.zh.md)

## 一轮对话中会收到哪些事件

- 调用 `prompt` 前注册订阅。`MessageUpdate` 提供文本、推理和工具调用更新。界面可直接追加文本增量，工具参数则可通过脱敏后的预览显示当时的进度。
- 每个工具完成时就会发出 `ToolExecutionEnd`。模型依次请求 A、B 时，B 可能先结束，但工具结果消息和下一次模型请求仍按 A、B 排列。只要其中一个工具要求 `ExecutionMode::Sequential`，整批就按顺序执行。
- `TurnEnd` 表示一次模型轮次结束。Agent 可以带着工具结果再次请求模型。`AgentEnd` 表示本次运行结束，通过 `into_execution_result()` 判断成功、取消或失败。

### 工具结果与诊断

把供模型阅读的输出放入 `ToolResult.content`。工具失败时设置 `is_error`，输出截短时设置 `truncated`。应用可从 `ToolExecutionEnd` 读取结构化诊断。执行时始终使用经过授权的参数，脱敏后的事件输出供观察使用。

## 继续、取消与订阅

| 你想做什么 | 调用方式 |
| --- | --- |
| 在已有对话里追加用户消息 | 调用 `continue_(text)`。 |
| 从历史继续，避免重复发送用户输入 | 末条是用户消息或工具结果时，调用 `continue_from_context()`。末条是助手回复时，先加入待处理输入。 |
| 运行期间调整方向 | 开始前取得 `agent.control_handle()`。用 `steer` 在下一次检查时插入指令，用 `follow_up` 安排当前工具续轮及引导队列之后的任务。 |
| 停止运行 | 在另一个任务中通过控制句柄调用 `abort()`，等待本次运行返回后再复用 Agent。 |
| 等待异步事件处理 | 用 `subscribe_async` 注册处理函数。Agent 按注册顺序等待，包括最后一次 `AgentEnd` 通知。结束后可对订阅调用 `unsubscribe()`。 |
| 决定是否开始下一轮 | 实现 `AgentHooks::finish_turn`。它在 `TurnEnd` 前收到本轮消息和工具结果。返回 `TurnDecision::Stop` 可结束运行，将排队的输入留待以后处理。 |
| 展示当前工具的参数 | `subscribe_tool_previews` 在每次增量交付当前工具槽和该时点的脱敏参数。其余事件沿用普通公开事件。 |
| 跳过工具参数增量 | 只需要工具开始、结束和执行事件时，使用 `subscribe_without_tool_deltas`。其他订阅仍可接收每条参数增量。 |

## 模型代理和自定义行为

连接兼容 Pi 的模型代理，可使用 [proxy_text.rs](examples/proxy_text.rs)。沿用文本示例的清单，并添加 `serde_json = "1"`。把 `OPI_PI_PROXY_URL` 设为代理的基础地址，`OPI_PI_PROXY_TOKEN` 设为代理的 Bearer 令牌，`OPI_PI_MODEL_FILE` 指向包含完整 Pi 聊天模型的 JSON 文件。该入口向 `POST /api/stream` 发送模型和对话，代理负责上游供应商的认证。

需要提供系统提示或自定义 `AgentHooks` 时使用 `Agent::new`。用 `AgentRequestOptions` 设置跨轮次生效的模型请求选项。需自行接收底层循环事件时，可使用 `agent_loop`。终端会话的保存、压缩和命令 RPC 见[编码 Agent 手册](../opi-coding-agent/README.zh.md)。

## 公开 API 的使用范围

嵌入应用时可使用本手册介绍的 Agent、事件、工具和钩子接口。0.x 版本可能增加事件类型，匹配公开事件时请保留兜底分支。直接使用底层会话、命令或扩展协议的应用应固定兼容版本。在仓库根目录运行 `cargo doc -p opi-agent --no-deps --open` 可查阅当前源码的 API 参考。

[MIT 许可证](../../LICENSE)
