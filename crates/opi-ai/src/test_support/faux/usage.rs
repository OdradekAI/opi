use std::sync::Arc;

use serde_json::{Value, json};

use crate::message::{
    AssistantContent, ImageSource, InputContent, MediaType, Message, OutputContent,
};
use crate::provider::Request;
use crate::schema::js::{JsonRendering, render_json};
use crate::stream::Usage;
use crate::transcript::system_message_text;

use super::cache::{CacheWrite, PromptCache};

pub(super) fn counts(input: u32, output: u32, read: u32, write: u32) -> Usage {
    let usage = Usage::reported(input, output, read, write, None, None);
    let total = usage.bucket_total_tokens();
    usage.with_total_tokens(Some(total))
}

fn tokens(units: usize) -> u32 {
    u32::try_from(units.div_ceil(4)).unwrap_or(u32::MAX)
}

pub(super) fn text_tokens(text: &str) -> u32 {
    tokens(text_units(text))
}

fn text_units(text: &str) -> usize {
    if text.is_ascii() {
        text.len()
    } else {
        text.encode_utf16().count()
    }
}

pub(super) fn estimate(
    cache: Option<&CacheWrite>,
    request: &Request,
    output: &[AssistantContent],
) -> Usage {
    let messages = request.context.messages();
    let output = output_tokens(output);
    match cache {
        Some(cache) => cached_usage(cache, render_prompt(messages).into(), output),
        None => counts(input_tokens(messages), output, 0, 0),
    }
}

/// A value-only deferred reply needs accounting inputs until the first ready
/// fetch. Its original request and telemetry context have already finished.
pub(super) enum DeferredPrompt {
    Tokens(u32),
    Cached { session: Arc<str>, prompt: Arc<str> },
}

impl DeferredPrompt {
    pub(super) fn from_request(request: &Request) -> Self {
        let messages = request.context.messages();
        match PromptCache::session(request) {
            Some(session) => Self::Cached {
                session: session.into(),
                prompt: render_prompt(messages).into(),
            },
            None => Self::Tokens(input_tokens(messages)),
        }
    }

    pub(super) fn finish(self, cache: &Arc<PromptCache>, output: &[AssistantContent]) -> Usage {
        let output = output_tokens(output);
        match self {
            Self::Tokens(input) => counts(input, output, 0, 0),
            Self::Cached { session, prompt } => {
                cached_usage(&cache.begin_session(session), prompt, output)
            }
        }
    }
}

fn render_prompt(messages: &[Message]) -> String {
    messages
        .iter()
        .map(render_message)
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn input_tokens(messages: &[Message]) -> u32 {
    if let [Message::User(user)] = messages
        && let [InputContent::Text { text }] = user.content.as_slice()
    {
        tokens("user:".len().saturating_add(text_units(text)))
    } else {
        text_tokens(&render_prompt(messages))
    }
}

fn output_tokens(output: &[AssistantContent]) -> u32 {
    match output {
        [
            AssistantContent::Text { text, .. } | AssistantContent::Thinking { thinking: text, .. },
        ] => text_tokens(text),
        _ => text_tokens(&render_assistant(output)),
    }
}

fn cached_usage(cache: &CacheWrite, prompt: Arc<str>, output: u32) -> Usage {
    let input = text_tokens(&prompt);
    let previous = cache.replace(prompt.clone());
    let read = previous.map_or(0, |previous| {
        tokens(
            previous
                .encode_utf16()
                .zip(prompt.encode_utf16())
                .take_while(|(a, b)| a == b)
                .count(),
        )
    });
    counts(0, output, read, input.saturating_sub(read))
}

fn render_message(message: &Message) -> String {
    let (role, body) = match message {
        Message::System(system) => {
            let mut parts = vec![system_message_text(system)];
            parts.extend(
                system
                    .tools_removed
                    .iter()
                    .map(|tool| format!("tool-:{}", json!({ "name": tool.name }))),
            );
            parts.extend(system.tools_added.iter().map(|tool| {
                let mut value = json!({
                    "name": tool.name,
                    "description": tool.description,
                    "parameters": tool.input_schema,
                });
                if let Some(sampling) = &tool.constrained_sampling {
                    value["constrainedSampling"] = json!(sampling);
                }
                format!(
                    "tool+:{}",
                    render_json(&value, JsonRendering::SchemaLiteral)
                )
            }));
            parts.retain(|part| !part.is_empty());
            ("system", parts.join("\n"))
        }
        Message::User(user) => {
            let parts = user.content.iter().map(|content| match content {
                InputContent::Text { text } => text.clone(),
                InputContent::Image { source, media_type } => render_image(source, *media_type),
            });
            ("user", parts.collect::<Vec<_>>().join("\n"))
        }
        Message::Assistant(assistant) => ("assistant", render_assistant(&assistant.content)),
        Message::ToolResult(result) => {
            let parts = std::iter::once(result.tool_name.clone()).chain(result.content.iter().map(
                |content| match content {
                    OutputContent::Text { text } => text.clone(),
                    OutputContent::Image { source, media_type } => {
                        render_image(source, *media_type)
                    }
                },
            ));
            ("toolResult", parts.collect::<Vec<_>>().join("\n"))
        }
    };
    format!("{role}:{body}")
}

fn render_assistant(blocks: &[AssistantContent]) -> String {
    blocks
        .iter()
        .map(|content| match content {
            AssistantContent::Text { text, .. } => text.clone(),
            AssistantContent::Thinking { thinking, .. } => thinking.clone(),
            AssistantContent::RedactedThinking { .. } => String::new(),
            AssistantContent::ToolCall { tool_call } => {
                let arguments = serde_json::from_str::<Value>(&tool_call.arguments).map_or_else(
                    |_| tool_call.arguments.clone(),
                    |value| render_json(&value, JsonRendering::SchemaLiteral),
                );
                format!("{}:{arguments}", tool_call.name)
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn render_image(source: &ImageSource, media_type: MediaType) -> String {
    let length = match source {
        ImageSource::Url { url } => url.encode_utf16().count(),
        ImageSource::Base64 { data } => data.encode_utf16().count(),
        ImageSource::Bytes { data } => data.len().div_ceil(3).saturating_mul(4),
    };
    format!("[image:{}:{length}]", media_type.as_str())
}
