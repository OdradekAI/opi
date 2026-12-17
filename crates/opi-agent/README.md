# opi-agent

[简体中文](README.zh.md) · [opi workspace](../../README.md)

Embed a conversational agent in a Rust application. Give it a model from [opi-ai](../opi-ai/README.md), subscribe to its replies and register the tools your application allows it to run. The agent keeps the conversation in memory and sends tool results back to the model.

## Quick start

Use Rust 1.97 or later. Set `ANTHROPIC_API_KEY` in your shell, then run the text example from the root of this checkout.

```sh
cargo run -p opi-agent --example stream_text
```

You should see the reply arrive a piece at a time, followed by `Agent finished`. The example registers the built-in providers. Once your application has a `Models` collection with the chosen route, the conversation takes only a few calls.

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

### Use it in your own project

Create a binary project next to the `opi` checkout with `cargo new my-agent`. Use the following manifest and add the patch table below to the same file. Both the checkout and the published crate carry version `0.9.0`. These examples use the checkout's `Agent::for_model`. For the published version, use the configured `Agent::new` constructor.

```toml
[package]
name = "opi-agent-stream-text"
version = "0.1.0"
edition = "2024"

[dependencies]
opi-agent = "=0.9.0"
opi-ai = "=0.9.0"
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

```toml
[patch.crates-io]
opi-agent = { path = "../opi/crates/opi-agent" }
opi-ai = { path = "../opi/crates/opi-ai" }
opi-telemetry = { path = "../opi/crates/opi-telemetry" }
```

Copy [stream_text.rs](examples/stream_text.rs) to `src/main.rs` and run `cargo run` from your new project. Adjust the three paths if the checkout is elsewhere. The example uses the default provider and catalog features. See the [provider guide](../opi-ai/docs/provider-auth.md) for other models and credentials.

## Register and authorize a tool

The [authorized tool example](examples/authorized_tool.rs) asks the model to double 21. It registers a `double` tool with an integer argument and supplies a `ToolAuthorizer`. Run both choices with the same provider key.

```sh
cargo run -p opi-agent --example authorized_tool -- --allow
cargo run -p opi-agent --example authorized_tool -- --deny
```

When the model requests `double`, allowing it lets the handler return `42` to the next model turn. Denying it returns an error result to the model and leaves the execution count at zero. To try it in a second application, use this manifest, append the same patch table and copy the example to `src/main.rs`. Then run `cargo run -- --allow` or `cargo run -- --deny`.

```toml
[package]
name = "opi-agent-authorized-tool"
version = "0.1.0"
edition = "2024"

[dependencies]
opi-agent = "=0.9.0"
opi-ai = "=0.9.0"
serde_json = "1"
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
tokio-util = "0.7"
```

Implement `Tool` for the handler and describe its arguments with JSON Schema. Register the handler and its trusted identity together using `Agent::set_tools`. The agent validates the **final** arguments before calling your authorizer. The handler receives the same normalized arguments the host approved. [Schema guide](../opi-ai/src/schema/README.md)

## Events during a turn

- Subscribe before calling `prompt`. `MessageUpdate` delivers text, thinking and tool-call updates. Use text deltas for live output. Tool updates expose a redacted preview of the arguments at that point in time.
- `ToolExecutionEnd` arrives as each tool finishes. If the model asks for A then B, B can finish first. The result messages and the next model request still list A then B. A tool can request `ExecutionMode::Sequential` to run the whole batch in order.
- `TurnEnd` closes one model turn. The agent can then call the model again with the tool results. `AgentEnd` closes the run. Inspect `into_execution_result()` to distinguish success from cancellation or failure.

### Tool results and diagnostics

Return model-readable output in `ToolResult.content`. Use `is_error` for a tool failure and `truncated` when you shorten its output. The application can read structured tool diagnostics from `ToolExecutionEnd`. Keep the arguments that authorized execution separate from redacted event output.

## Continue, cancel, and subscribe

| What you want to do | How |
| --- | --- |
| Send another user message | Call `continue_(text)` on an existing conversation. |
| Resume from history without repeating input | Call `continue_from_context()` when the last message is a user message or tool result. An assistant tail needs queued input. |
| Change direction during a run | Take `agent.control_handle()` before starting. Use `steer` for instructions at the next steering check, or `follow_up` for work after the current tool continuation and steering queue. |
| Stop a run | Call `abort()` on the control handle from another task and await the run result before reusing the agent. |
| Wait for an event handler | Register it with `subscribe_async`. The agent awaits handlers in registration order, including the final `AgentEnd`. Call `unsubscribe()` on a subscription when finished. |
| Decide whether to start another turn | Implement `AgentHooks::finish_turn`. It receives the completed message and tool results before `TurnEnd`. Return `TurnDecision::Stop` to leave queued input for a later run. |
| Display the active tool preview | Use `subscribe_tool_previews` for the active content index and its redacted arguments at each delta. All other events use the normal public event. |
| Skip tool argument deltas | Use `subscribe_without_tool_deltas` when you only need tool start, end and execution events. Other listeners can still receive every delta. |

## Model proxies and custom behavior

For a Pi-compatible model proxy, use [proxy_text.rs](examples/proxy_text.rs). Use the text example's manifest and add `serde_json = "1"`. Set `OPI_PI_PROXY_URL` to the proxy's base URL, `OPI_PI_PROXY_TOKEN` to its bearer token and `OPI_PI_MODEL_FILE` to a JSON file containing the complete Pi chat model. The route sends the selected model and conversation to `POST /api/stream`. The proxy handles the upstream provider credentials.

Use `Agent::new` when the host supplies a system prompt or custom `AgentHooks`. `AgentRequestOptions` configures model requests across turns. Use the low-level `agent_loop` when your application supplies its own event sink. For saved terminal sessions, compaction and command RPC, see the [coding agent manual](../opi-coding-agent/README.md).

## API surface classification

Embed against the documented Agent, event, tool and hook interfaces. Public event enums can gain variants in 0.x, so include a fallback in matches. Hosts using the lower-level session, command or extension protocols should pin compatible versions. Generate the API reference for your checkout with `cargo doc -p opi-agent --no-deps --open`.

[MIT license](../../LICENSE)
