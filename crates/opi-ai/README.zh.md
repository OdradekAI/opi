# opi-ai

[English](README.md)

在 Rust 应用中调用聊天、图像生成和分类模型。可以先拿到一条完整回复，再改为流式显示，或向模型提供工具并把执行结果发回。对话历史由应用保存。需要 Agent 自动处理工具续轮时，可使用 [opi-agent](../opi-agent/README.zh.md)。

[快速开始](#快速开始) · [模型与凭据](#供应商与模型) · [流式输出](#流式输出) · [工具调用](#工具调用与续轮) · [图像与分类](#图像与分类) · [专题参考](#专题参考)

## 安装

使用 Rust 1.97 或更高版本。以下示例使用当前 `0.8.4` 源码，其中包含注册表版本发布后新增的接口。在 `opi` 仓库的同级目录创建一个二进制项目。

```sh
cargo new hello-opi
cd hello-opi
```

在 `Cargo.toml` 中加入下面的依赖。如果源码仓库位于其他目录，请调整路径。

```toml
[dependencies]
opi-ai = { path = "../opi/crates/opi-ai" }
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

## 快速开始

在终端中设置 `ANTHROPIC_API_KEY`。如果想先试一次，可以直接在 opi 仓库根目录运行 `cargo run -p opi-ai --example quick_start`，终端会打印模型的回复。[完整示例](examples/quick_start.rs)

在自己的项目里，把下面的程序保存为 `src/main.rs` 并运行 `cargo run`。应用启动时注册一次供应商，选中模型后即可发送消息。要改用 OpenAI，请设置 `OPENAI_API_KEY`，并将传给 `ask` 的供应商和模型改为 `"openai", "gpt-4o-mini"`。

```rust
use std::error::Error;
use std::sync::Arc;

use opi_ai::http::HttpClient;
use opi_ai::message::{AssistantMessage, InputContent, Message, UserMessage, assistant_content_text};
use opi_ai::provider::Request;
use opi_ai::providers::collection::register_builtin;
use opi_ai::transcript::{Context, normalize_context};
use opi_ai::{AmbientAuthContext, ChatModelRecord, Models};

type AppResult<T> = Result<T, Box<dyn Error>>;

#[tokio::main]
async fn main() -> AppResult<()> {
    let mut models = Models::new();
    register_builtin(
        &mut models, Arc::new(AmbientAuthContext),
        Arc::new(HttpClient::new()), &Default::default(),
    )?;

    let reply = ask(&models, "anthropic", "claude-sonnet-4-5", "Say hello.").await?;
    println!("{}", assistant_content_text(&reply.content));
    Ok(())
}

pub async fn ask(
    models: &Models, provider: &str, id: &str, prompt: &str,
) -> AppResult<AssistantMessage> {
    let info = models.get_model(provider, id).ok_or("unknown chat model")?;
    let record = ChatModelRecord::new(provider, info);
    let context = normalize_context(Context {
        messages: vec![Message::User(UserMessage {
            content: vec![InputContent::Text { text: prompt.into() }],
            timestamp_ms: opi_ai::time::now_ms(),
        })],
        ..Default::default()
    })?;
    let request = Request {
        model: format!("{provider}:{id}"),
        context,
        max_tokens: Some(256),
        temperature: None,
        sampling_params: None,
        thinking: Default::default(),
        stop_sequences: vec![],
        metadata: None,
        cancel: Default::default(),
        timeout: None,
        extra_headers: vec![],
        cache_retention: Default::default(),
        session_id: None,
        callbacks: Default::default(),
        telemetry_context: None,
        projection: Default::default(),
        transport: Default::default(),
    };
    Ok(models.complete_simple(record, request, Default::default())
        .await.map_err(|failure| failure.into_parts().1)?)
}
```

## 供应商与模型

模型 ID 属于特定的供应商和操作。聊天用 `get_model`，图像生成用 `image_model`，分类用 `classifier_model`。下表中的示例均可在[内置目录](resources/catalog/builtin/catalog.json)中找到。

| 供应商 | 操作 | 模型 ID 示例 | 密钥环境变量 |
| --- | --- | --- | --- |
| `anthropic` | 聊天 | `claude-sonnet-4-5` | `ANTHROPIC_API_KEY` |
| `openai` | 聊天 | `gpt-4o-mini` | `OPENAI_API_KEY` |
| `google` | 聊天 | `gemini-2.5-flash` | `GEMINI_API_KEY` |
| `deepseek` | 聊天 | `deepseek-v4-pro` | `DEEPSEEK_API_KEY` |
| `openrouter` | 图像生成 | `black-forest-labs/flux.2-pro` | `OPENROUTER_API_KEY` |
| `typesafe` | 分类 | `jev-latest` | `TYPESAFE_API_KEY` |

浏览内置目录可以离线进行。将下面的函数加入快速开始示例，把 `main` 中调用 `ask` 和打印回复的两行替换为 `list_models(&models);`。

```rust
pub fn list_models(models: &Models) {
    for provider in models.provider_ids() {
        for model in models.get_all_models(Some(provider)) {
            println!("{provider}  {}  {}", model.operation().as_str(), model.id());
        }
    }
}
```

要按本机已配置的凭据筛选聊天模型，可用 `models.get_available(Some("anthropic")).await?`。账号实际能调用哪些模型由供应商决定。OAuth 登录、Azure 部署、AWS 凭据与 Vertex 配置见[供应商接入指南](docs/provider-auth.zh.md)。

## 流式输出

添加依赖 `futures-util = "0.3"`。把 `ask` 末尾的 `complete_simple` 表达式替换为 `stream_reply(models, record, request).await`。删除 `main` 最后的 `println!` 即可避免重复打印回复。

```rust
pub async fn stream_reply(
    models: &Models, record: ChatModelRecord, request: Request,
) -> AppResult<AssistantMessage> {
    use std::io::{self, Write};
    use futures_util::StreamExt;
    use opi_ai::AssistantStreamEvent;

    let mut call = models.stream_simple(record, request, Default::default());
    while let Some(event) = call.next().await {
        match event.map_err(|failure| failure.into_parts().1)? {
            AssistantStreamEvent::TextDelta { delta, .. } => {
                print!("{delta}");
                io::stdout().flush()?;
            }
            AssistantStreamEvent::Done { message, .. } => return Ok(message),
            _ => {}
        }
    }
    Err("stream ended without a final message".into())
}
```

用 `TextDelta` 逐段显示文本。`Done` 包含最终消息、停止原因和用量。出错时可用 `CallFailure::message()` 取回部分回复，`cause()` 给出具体错误。要从另一个任务取消请求，在发起调用前克隆 `request.cancel`，随后对该令牌调用 `cancel()`。[完整流式示例](examples/quick_start_stream.rs)

## 工具调用与续轮

添加 `serde_json = "1"`，在快速开始示例的 `Context` 中设置 `tools: vec![weather_tool()]`，然后询问东京的天气。

```rust
pub fn weather_tool() -> opi_ai::message::ToolDef {
    opi_ai::message::ToolDef {
        name: "get_weather".into(),
        description: "Look up the weather for one city.".into(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": { "city": { "type": "string" } },
            "required": ["city"]
        }),
        constrained_sampling: None,
    }
}
```

1. 将完整的助手回复保存在历史中，读取其中的 `AssistantContent::ToolCall`。流式传来的参数片段可用于显示进度。
2. 按工具名找到处理函数，校验完整参数，并在执行前检查应用的授权策略。[Schema 使用手册](src/schema/README.zh.md)
3. 为每次调用追加一条 `Message::ToolResult`，沿用原来的 `tool_call_id` 和 `tool_name`。归一化更新后的历史，随下一次请求发给模型。模型直接回复且没有请求工具时结束。

[天气工具示例](examples/tool_loop.rs)展示了完整的往返过程。把上述完整示例复制到自己的项目时，还需添加 `tokio-util = "0.7"` 以使用取消令牌，并按需加入上文的流式输出和工具依赖。保存对话、切换供应商后继续对话的用法见[上下文与回放](docs/utilities.zh.md)。

## 图像与分类

**给聊天模型发送图像。** 选择支持 `capabilities.supports_images` 的聊天模型，将带有媒体类型和来源的 `InputContent::Image` 与用户文本一起发送。

**生成图像。** 设置 `OPENROUTER_API_KEY`，把下面的函数加入快速开始示例。在 `main` 中，用 `let blocks = draw(&models).await?;` 替换聊天调用和打印回复的两行。从 `ImagesOutput::Image` 取出 MIME 类型和 Base64 数据，即可显示或保存图像。

```rust
pub async fn draw(models: &Models) -> AppResult<Vec<opi_ai::images::ImagesOutput>> {
    use opi_ai::images::{ImagesContext, ImagesInput};

    let model = models.image_model("openrouter", "black-forest-labs/flux.2-pro")?;
    let context = ImagesContext {
        input: vec![ImagesInput::Text { text: "A red kite above a beach".into() }],
    };
    let result = models.generate_images(model, context, Default::default()).await;
    if let Some(error) = result.error { return Err(error.into()); }
    Ok(result.output)
}
```

**对结构化数据分类。** 设置 `TYPESAFE_API_KEY` 并添加 `serde_json = "1"`。用 `classify_build(&models).await?;` 替换聊天调用和打印回复的两行。按提问时设置的 ID（这里是 `passing`）读取答案。

```rust
pub async fn classify_build(models: &Models) -> AppResult<()> {
    use opi_ai::classifier::{ClassifierAnswer, ClassifierContext, ClassifierQuestion};

    let model = models.classifier_model("typesafe", "jev-latest")?;
    let question = ClassifierQuestion::Bool {
        instructions: "Did the tests pass?".into(),
        true_criteria: "Every test passed.".into(),
        false_criteria: "At least one test failed.".into(),
    };
    let context = ClassifierContext {
        state: serde_json::json!({ "passed": 48, "failed": 0 }),
        questions: [("passing".into(), question)].into_iter().collect(),
        images: None,
    };
    let result = models.classify(model, context, Default::default()).await;
    if let Some(error) = result.error { return Err(error.into()); }
    let Some(ClassifierAnswer::Bool { probability }) = result.answers.get("passing") else {
        return Err("expected a boolean answer for passing".into());
    };
    println!("Probability that the tests passed: {probability:.2}");
    Ok(())
}
```

## Cargo 功能选项

| 应用需要的能力 | Cargo 配置 |
| --- | --- |
| 内置供应商、模型目录、OAuth 和 tracing 集成 | 默认配置 |
| 使用内置供应商，同时关闭 tracing 集成 | `default-features = false, features = ["builtins"]` |
| 用 `Catalog::builtin()` 离线查看目录 | `default-features = false, features = ["catalog-bundled"]` |
| Pi 模型流代理或自定义 Pi Decision 分类器 | `default-features = false, features = ["http-transport"]` |
| JSON Schema、核心类型或脚本化模型测试 | `default-features = false` |

## 专题参考

| 任务 | 文档 |
| --- | --- |
| 配置凭据、登录或刷新目录 | [供应商与认证](docs/provider-auth.zh.md) |
| 使用自定义端点、原生选项或图像输入 | [供应商 API](docs/providers.zh.md) |
| 校验工具参数，保存和回放对话 | [工具与上下文](docs/utilities.zh.md) |
| 读取用量并估算费用 | [用量与价格](docs/cost-pricing.zh.md) |
| 配置 TLS 和代理、取消调用或获取延迟结果 | [网络传输](docs/transport.zh.md) |
| 用预设响应测试应用 | [离线测试](docs/testing.zh.md) |
| 观测模型请求 | 通过 `Request::telemetry_context` 传入 [opi-telemetry](../opi-telemetry/README.zh.md) 的上下文。 |

## 许可证

[MIT](LICENSE) · [NOTICE](NOTICE)
