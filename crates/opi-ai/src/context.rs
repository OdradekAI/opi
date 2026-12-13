//! Context occupancy estimates for request budgets and compaction decisions.
//!
//! Estimates use 3.5 UTF-16 code units per token and 4,800 equivalent chars
//! per image, rounding up at message granularity: each user or tool-result
//! message rounds once over its blocks, each assistant message rounds once
//! over its text/thinking/tool-call characters, and a system message rounds
//! its rendered body and sections once plus each tool list (added/removed)
//! separately. The last applicable positive usage outside failed or aborted
//! responses anchors the estimate. Only messages after the anchor are estimated. A newer prefix
//! timestamp invalidates older usage (for example after compaction). These
//! are budgeting estimates, not token billing.

use std::io::{self, Write};

use serde::Serialize;
use serde_json::Value;

use crate::message::{AssistantContent, InputContent, Message, OutputContent, ToolCall, ToolDef};
use crate::stream::{StopReason, Usage};
use crate::types::tools::{ConstrainedSampling, StrictPreference};

/// UTF-16 code units per estimated token.
const CHARS_PER_TOKEN_NUMERATOR: u64 = 2;
const CHARS_PER_TOKEN_DENOMINATOR: u64 = 7;
/// Image-equivalent character count per image block.
const ESTIMATED_IMAGE_CHARS: u64 = 4_800;
const REDACTED_THINKING_CHARS: u64 = "[Reasoning redacted]".len() as u64;

fn chars_to_tokens(chars: u64) -> u64 {
    (chars * CHARS_PER_TOKEN_NUMERATOR).div_ceil(CHARS_PER_TOKEN_DENOMINATOR)
}

/// Context usage and the applicable provider-usage anchor, if any.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextUsageEstimate {
    /// Anchor usage plus the estimated tail, or the full estimate without an anchor.
    pub tokens: u64,
    /// Positive provider usage at the anchor, or zero without an anchor.
    pub usage_tokens: u64,
    /// Estimated tokens after the anchor, or the full estimate without an anchor.
    pub trailing_tokens: u64,
    /// Zero-based index in the supplied message slice.
    pub last_usage_index: Option<usize>,
}

fn text_chars(text: &str) -> u64 {
    text.encode_utf16().count() as u64
}

/// Approximate text tokens without requiring a provider-specific tokenizer.
pub fn estimate_text_tokens(text: &str) -> u64 {
    chars_to_tokens(text_chars(text))
}

/// Borrowed text or blocks from either side of a tool exchange.
#[derive(Debug, Clone, Copy)]
pub enum TextAndImageContent<'a> {
    Text(&'a str),
    Input(&'a [InputContent]),
    Output(&'a [OutputContent]),
}

/// Approximate text and image tokens. Sum the blocks before rounding once.
/// Image sources, dimensions and media types do not affect the estimate.
pub fn estimate_text_and_image_content_tokens(content: TextAndImageContent<'_>) -> u64 {
    let chars = match content {
        TextAndImageContent::Text(text) => text_chars(text),
        TextAndImageContent::Input(blocks) => blocks
            .iter()
            .map(|block| match block {
                InputContent::Text { text } => text_chars(text),
                InputContent::Image { .. } => ESTIMATED_IMAGE_CHARS,
            })
            .sum(),
        TextAndImageContent::Output(blocks) => blocks
            .iter()
            .map(|block| match block {
                OutputContent::Text { text } => text_chars(text),
                OutputContent::Image { .. } => ESTIMATED_IMAGE_CHARS,
            })
            .sum(),
    };
    chars_to_tokens(chars)
}

// Use JavaScript's compact spelling for floating-point values. Integer
// serialization keeps Rust's exact JSON integers, including large values.
struct ContextJson;

impl serde_json::ser::Formatter for ContextJson {
    fn write_f64<W: Write + ?Sized>(&mut self, writer: &mut W, value: f64) -> io::Result<()> {
        writer.write_all(crate::schema::ecma_number::js_number_to_string(value).as_bytes())
    }
}

fn json_chars(value: &(impl Serialize + ?Sized)) -> u64 {
    let mut bytes = Vec::new();
    match value.serialize(&mut serde_json::Serializer::with_formatter(
        &mut bytes,
        ContextJson,
    )) {
        Ok(()) => text_chars(std::str::from_utf8(&bytes).expect("JSON serialization is UTF-8")),
        Err(_) => text_chars("[unserializable]"),
    }
}

fn estimate_list_tokens(items: &[impl Serialize]) -> u64 {
    if items.is_empty() {
        0
    } else {
        chars_to_tokens(json_chars(items))
    }
}

fn estimate_tool_declarations(tools: &[ToolDef]) -> u64 {
    // Only the estimate uses this declaration shape. Stored tool definitions
    // and the target provider's actual wire schema have their own encodings.
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Declaration<'a> {
        name: &'a str,
        description: &'a str,
        parameters: &'a Value,
        #[serde(skip_serializing_if = "Option::is_none")]
        constrained_sampling: Option<Constraint<'a>>,
    }

    #[derive(Serialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    enum Constraint<'a> {
        JsonSchema { strict: StrictPreference },
        Grammar { variants: GrammarVariants<'a> },
    }

    #[derive(Serialize)]
    struct GrammarVariants<'a> {
        #[serde(skip_serializing_if = "Option::is_none")]
        openai_lark: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        openai_regex: Option<&'a str>,
    }

    let declarations: Vec<_> = tools
        .iter()
        .map(|tool| {
            let constrained_sampling =
                tool.constrained_sampling
                    .as_ref()
                    .map(|constraint| match constraint {
                        ConstrainedSampling::JsonSchema { strict } => {
                            Constraint::JsonSchema { strict: *strict }
                        }
                        ConstrainedSampling::Grammar {
                            openai_lark,
                            openai_regex,
                        } => Constraint::Grammar {
                            variants: GrammarVariants {
                                openai_lark: openai_lark.as_deref(),
                                openai_regex: openai_regex.as_deref(),
                            },
                        },
                    });
            Declaration {
                name: &tool.name,
                description: &tool.description,
                parameters: &tool.input_schema,
                constrained_sampling,
            }
        })
        .collect();
    estimate_list_tokens(&declarations)
}

fn tool_call_chars(call: &ToolCall) -> u64 {
    let arguments = if call.arguments_error.is_some() {
        text_chars("{}")
    } else if let Ok(value @ Value::Object(_)) = serde_json::from_str(&call.arguments) {
        json_chars(&value)
    } else {
        // Open or legacy calls may carry raw text without a final parse verdict.
        text_chars(&call.arguments)
    };
    text_chars(&call.name) + arguments
}

/// Approximate one message, including tool arguments and image content.
pub fn estimate_message_tokens(message: &Message) -> u64 {
    match message {
        // A system message rounds its rendered body and sections once, then
        // adds the serialized added/removed tool lists, each rounded once.
        Message::System(system) => {
            estimate_text_tokens(&crate::transcript::system_message_text(system))
                + estimate_tool_declarations(&system.tools_added)
                + estimate_list_tokens(&system.tools_removed)
        }
        Message::User(message) => {
            estimate_text_and_image_content_tokens(TextAndImageContent::Input(&message.content))
        }
        Message::ToolResult(message) => {
            estimate_text_and_image_content_tokens(TextAndImageContent::Output(&message.content))
        }
        Message::Assistant(message) => chars_to_tokens(
            message
                .content
                .iter()
                .map(|content| match content {
                    AssistantContent::Text { text, .. } => text_chars(text),
                    AssistantContent::Thinking { thinking, .. } => text_chars(thinking),
                    AssistantContent::RedactedThinking { .. } => REDACTED_THINKING_CHARS,
                    AssistantContent::ToolCall { tool_call } => tool_call_chars(tool_call),
                })
                .sum(),
        ),
    }
}

/// Context tokens accounted for by one provider usage block.
///
/// A known positive independently reported total wins even when it differs
/// from the bucket sum. When the total is absent or explicit zero, a positive
/// bucket sum applies only when the parent buckets are fully known
/// (`reported`); unknown buckets are never filled with zero and child
/// subsets are never added again.
pub fn calculate_context_tokens(usage: &Usage) -> u64 {
    if let Some(total) = usage.total_tokens.filter(|total| *total > 0) {
        return total;
    }
    if !usage.is_reported() {
        return 0;
    }
    usage.bucket_total_tokens()
}

/// Estimate the current request context, including its system and tool schema.
///
/// The last applicable positive usage (non-error, non-aborted response with a
/// timestamp not older than its prefix) anchors the estimate. Only messages
/// after the anchor are estimated. Reported usage already includes the
/// system and tools, so the `system` and `tools` parameters count only when
/// no anchor exists. Applicable usage crosses model identities: the anchor
/// replaces the content estimate instead of lower-bounding it.
pub fn estimate_context_tokens(
    system: Option<&str>,
    messages: &[Message],
    tools: &[ToolDef],
) -> ContextUsageEstimate {
    let mut latest_prefix_timestamp = i64::MIN;
    let mut usage_tokens = 0;
    let mut usage_index = None;
    for (index, message) in messages.iter().enumerate() {
        if let Message::Assistant(assistant) = message {
            // A newer prefix message inserted after this response (for
            // example a compaction summary) invalidates its usage.
            if assistant.timestamp_ms >= latest_prefix_timestamp
                && !matches!(
                    assistant.stop_reason,
                    StopReason::Error | StopReason::Aborted
                )
            {
                let anchor = calculate_context_tokens(&assistant.usage);
                if anchor > 0 {
                    usage_tokens = anchor;
                    usage_index = Some(index);
                }
            }
        }
        let timestamp = match message {
            Message::System(message) => message.timestamp_ms,
            Message::User(message) => message.timestamp_ms,
            Message::ToolResult(message) => message.timestamp_ms,
            Message::Assistant(message) => message.timestamp_ms,
        };
        latest_prefix_timestamp = latest_prefix_timestamp.max(timestamp);
    }

    if let Some(index) = usage_index {
        let trailing_tokens = messages[index + 1..]
            .iter()
            .map(estimate_message_tokens)
            .fold(0u64, u64::saturating_add);
        return ContextUsageEstimate {
            tokens: usage_tokens.saturating_add(trailing_tokens),
            usage_tokens,
            trailing_tokens,
            last_usage_index: Some(index),
        };
    }

    let mut estimated = system.map(estimate_text_tokens).unwrap_or(0);
    estimated = estimated.saturating_add(estimate_tool_declarations(tools));
    for message in messages {
        estimated = estimated.saturating_add(estimate_message_tokens(message));
    }
    ContextUsageEstimate {
        tokens: estimated,
        usage_tokens: 0,
        trailing_tokens: estimated,
        last_usage_index: None,
    }
}
