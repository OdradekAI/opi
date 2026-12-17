# opi-ai

[简体中文](README.zh.md)

Call chat, image and classification models from Rust. Start with a complete reply, switch to a stream for interactive output, or add tools and pass their results back to the model. Your application owns the conversation history. For an agent that runs the tool loop for you, see [opi-agent](../opi-agent/README.md).

[Quick start](#quick-start) · [Models and credentials](#providers-and-models) · [Streaming](#streaming) · [Tools](#context-tools-and-continuation) · [Images and classification](#images-and-classification) · [Guides](#reference)

## Installation

Use Rust 1.97 or later. The examples below use this checkout of `0.9.0`, which includes APIs added since the registry release. Create a binary project next to the `opi` directory.

```sh
cargo new hello-opi
cd hello-opi
```

Add the following dependencies to `Cargo.toml`, adjusting the path if needed.

```toml
[dependencies]
opi-ai = { path = "../opi/crates/opi-ai" }
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

## Quick start

Set `ANTHROPIC_API_KEY` in your shell. To try a call immediately from the opi repository root, run `cargo run -p opi-ai --example quick_start`. It prints the model's reply. [Complete example](examples/quick_start.rs)

For your own project, save this program as `src/main.rs` and run `cargo run`. Register the built-in providers once, select a model and send it a user message. To use OpenAI instead, set `OPENAI_API_KEY` and pass `"openai", "gpt-4o-mini"` to `ask`.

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

## Providers and models

Model IDs are scoped to a provider and an operation. Use `get_model` for chat, `image_model` for image generation and `classifier_model` for classification. These entries are in the [bundled catalog](resources/catalog/builtin/catalog.json).

| Provider | Operation | Example model ID | API key |
| --- | --- | --- | --- |
| `anthropic` | Chat | `claude-sonnet-4-5` | `ANTHROPIC_API_KEY` |
| `openai` | Chat | `gpt-4o-mini` | `OPENAI_API_KEY` |
| `google` | Chat | `gemini-2.5-flash` | `GEMINI_API_KEY` |
| `deepseek` | Chat | `deepseek-v4-pro` | `DEEPSEEK_API_KEY` |
| `openrouter` | Image generation | `black-forest-labs/flux.2-pro` | `OPENROUTER_API_KEY` |
| `typesafe` | Classification | `jev-latest` | `TYPESAFE_API_KEY` |

You can browse the catalog offline. Add this function to the quick start and replace the `ask` and `println!` lines in `main` with `list_models(&models);`.

```rust
pub fn list_models(models: &Models) {
    for provider in models.provider_ids() {
        for model in models.get_all_models(Some(provider)) {
            println!("{provider}  {}  {}", model.operation().as_str(), model.id());
        }
    }
}
```

To list chat models with credentials configured on this machine, use `models.get_available(Some("anthropic")).await?`. The provider determines which models your account can call. For OAuth login, Azure deployments, AWS credentials and Vertex setup, see [connect a provider](docs/provider-auth.md).

## Streaming

Add `futures-util = "0.3"`. Replace the final `complete_simple` expression in `ask` with `stream_reply(models, record, request).await`. Remove the final `println!` from `main` to avoid printing the reply twice.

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

Display `TextDelta` as it arrives. `Done` contains the final message, stop reason and usage. On failure, `CallFailure::message()` gives you the partial message and `cause()` gives you the error. To cancel from another task, clone `request.cancel` before dispatch and call `cancel()` on that token. [Complete streaming example](examples/quick_start_stream.rs)

## Context, tools, and continuation

Add `serde_json = "1"`. Set `tools: vec![weather_tool()]` in the quick start's `Context`, then ask for the weather in Tokyo.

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

1. Keep the assistant's reply in history. Read its `AssistantContent::ToolCall` blocks. Streamed argument fragments let you display progress.
2. Resolve the tool name, validate the final arguments and apply your application's authorization policy before running the handler. [Schema guide](src/schema/README.md)
3. Append one `Message::ToolResult` for each call, using its original `tool_call_id` and `tool_name`. Normalize the updated history and send it in the next request. Finish when the model answers without calling a tool.

The [weather tool example](examples/tool_loop.rs) shows the full exchange. If you copy the linked example files into your own project, add `tokio-util = "0.7"` for their cancellation tokens and the dependencies named above for streaming and tools. For saving history or switching providers mid-conversation, see [context and replay](docs/utilities.md).

## Images and classification

**Send an image in chat.** Select a chat model with `capabilities.supports_images`. Include an `InputContent::Image` with its media type and source alongside the user's text.

**Generate an image.** Set `OPENROUTER_API_KEY` and add this function to the quick start. Replace the chat call and print statement in `main` with `let blocks = draw(&models).await?;`. Read the MIME type and base64 data in each `ImagesOutput::Image` to display or save the result.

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

**Classify structured data.** Set `TYPESAFE_API_KEY` and add `serde_json = "1"`. Call `classify_build(&models).await?;` in place of the chat call and print statement. The question ID (`passing` here) identifies the answer in the result.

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

## Feature profiles

| Your application needs | Cargo configuration |
| --- | --- |
| Built-in providers, catalog, OAuth and tracing integration | Default features |
| Built-ins without tracing integration | `default-features = false, features = ["builtins"]` |
| Offline catalog lookup with `Catalog::builtin()` | `default-features = false, features = ["catalog-bundled"]` |
| A Pi model-stream proxy or custom Pi Decision classifier | `default-features = false, features = ["http-transport"]` |
| JSON Schema, core types or scripted model tests | `default-features = false` |

## Reference

| Task | Guide |
| --- | --- |
| Configure credentials, log in or refresh a catalog | [Providers and authentication](docs/provider-auth.md) |
| Use a custom endpoint, native options or image inputs | [Provider APIs](docs/providers.md) |
| Validate tool arguments or save and replay a conversation | [Tools and context](docs/utilities.md) |
| Read usage and estimate cost | [Usage and pricing](docs/cost-pricing.md) |
| Configure TLS and proxies, cancel a call or fetch a deferred result | [Transport](docs/transport.md) |
| Test your integration with scripted responses | [Offline testing](docs/testing.md) |
| Observe a model request | Pass the context from [opi-telemetry](../opi-telemetry/README.md) in `Request::telemetry_context`. |

## License

[MIT](LICENSE) · [NOTICE](NOTICE)
