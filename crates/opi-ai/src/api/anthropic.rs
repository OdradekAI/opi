//! Anthropic Messages wire adapter.
//!
//! This module owns Anthropic SSE framing and event mapping, request
//! serialization, status/auth handling, streaming and native chat options.
//! The Provider profile lives in [`crate::providers::anthropic`].

use std::{borrow::Cow, sync::Arc};

use futures_util::{StreamExt, stream};
use secrecy::ExposeSecret;
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use crate::api::github_copilot_headers::{
    github_copilot_route_headers, is_github_copilot_managed_header, project_copilot_auth,
};
use crate::api::shared::headers::chat::{ChatHeaders, OptionsOverlay, anthropic_beta_option};
use crate::api::shared::headers::fetch_header_value;
use crate::api::strict_tool_limits;
use crate::auth::anthropic_federation::{FederationCache, OAUTH_API_BETA};
use crate::auth::{AuthInvalidPolicy, AuthScheme, ResolvedAuth};
use crate::message::{AssistantContent, AssistantMessage, ToolCall};
use crate::model_info::{AnthropicMessagesCompat, ModelInfo, WireCompat};
use crate::provider::routes::AnthropicRouteContext;
use crate::provider::{
    CacheRetention, EventStream, Provider, ProviderError, ProviderErrorSummary, Request,
};
use crate::stream::{
    AssistantStreamEvent, CancelAwareReceiverStream, StopReason, Usage, send_or_cancel,
};

pub(crate) mod threads;

// ---------------------------------------------------------------------------
// SSE line parser
// ---------------------------------------------------------------------------

/// Known Anthropic SSE event types.
static ANTHROPIC_EVENTS: &[&str] = &[
    "message_start",
    "content_block_start",
    "content_block_delta",
    "content_block_stop",
    "message_delta",
    "message_stop",
    "error",
];

/// A raw SSE frame extracted from the byte stream.
struct SseFrame {
    event: String,
    data: String,
}

/// Parsed result for a single SSE frame  - either a valid event or a parse error.
pub enum ParsedEvent {
    Valid(AnthropicEvent),
    UsageError(ProviderError),
    Malformed {
        event_type: String,
        data: String,
        error: String,
    },
}

/// Parse SSE text into frames, then deserialize each frame as an AnthropicEvent.
/// Returns [`ParsedEvent`] so callers can decide how to handle malformed data.
pub fn parse_sse_events(input: &str) -> impl Iterator<Item = ParsedEvent> + '_ {
    parse_sse_events_with_raw(input).map(|(parsed, _raw)| parsed)
}

/// Parse OpenRouter-compatible usage fields in addition to the standard
/// Anthropic event shape. Generic parsing intentionally leaves those fields
/// as opaque extension data, matching Pi's provider-gated accounting.
pub fn parse_sse_events_for_openrouter(input: &str) -> impl Iterator<Item = ParsedEvent> + '_ {
    parse_sse_events_with_raw_for_model(input, true).map(|(parsed, _raw)| parsed)
}

/// [`parse_sse_events`] paired with each processed frame's raw wire JSON (the
/// `data` payload parsed as a JSON value). Task 20.51: the raw-event callback
/// observes exactly these values, before normalization. Malformed frames carry
/// no raw value.
pub fn parse_sse_events_with_raw(
    input: &str,
) -> impl Iterator<Item = (ParsedEvent, Option<serde_json::Value>)> + '_ {
    parse_sse_events_with_raw_for_model(input, false)
}

/// [`parse_sse_events_with_raw`] with an explicit provider route flag.
pub fn parse_sse_events_with_raw_for_model(
    input: &str,
    is_openrouter: bool,
) -> impl Iterator<Item = (ParsedEvent, Option<serde_json::Value>)> + '_ {
    parse_frames(input).filter_map(move |frame| parse_sse_frame(frame, is_openrouter))
}

fn parse_sse_frame(
    frame: SseFrame,
    is_openrouter: bool,
) -> Option<(ParsedEvent, Option<serde_json::Value>)> {
    if !ANTHROPIC_EVENTS.contains(&frame.event.as_str()) {
        return None;
    }
    let raw = serde_json::from_str::<serde_json::Value>(&frame.data).ok();
    match serde_json::from_str::<AnthropicRawEvent>(&frame.data) {
        Ok(raw_event) => Some(match AnthropicEvent::from_raw(raw_event, is_openrouter) {
            Ok(event) => (ParsedEvent::Valid(event), raw),
            Err(error) => (ParsedEvent::UsageError(error), raw),
        }),
        Err(e) => Some((
            ParsedEvent::Malformed {
                event_type: frame.event,
                data: frame.data,
                error: e.to_string(),
            },
            raw,
        )),
    }
}

enum TransportParsedEvent {
    Public(ParsedEvent),
    Fallback { index: usize },
}

#[derive(Deserialize)]
#[serde(tag = "type")]
enum RawFallbackStart {
    #[serde(rename = "content_block_start")]
    Start {
        index: usize,
        content_block: RawFallbackBlock,
    },
}

#[derive(Deserialize)]
#[serde(tag = "type")]
enum RawFallbackBlock {
    #[serde(rename = "fallback")]
    Fallback,
}

fn parse_transport_events_with_raw_for_model(
    input: &str,
    is_openrouter: bool,
) -> impl Iterator<Item = (TransportParsedEvent, Option<serde_json::Value>)> + '_ {
    parse_frames(input).filter_map(move |frame| {
        if frame.event == "content_block_start"
            && let Ok(RawFallbackStart::Start {
                index,
                content_block: RawFallbackBlock::Fallback,
            }) = serde_json::from_str(&frame.data)
        {
            return Some((
                TransportParsedEvent::Fallback { index },
                serde_json::from_str(&frame.data).ok(),
            ));
        }
        parse_sse_frame(frame, is_openrouter)
            .map(|(parsed, raw)| (TransportParsedEvent::Public(parsed), raw))
    })
}

fn parse_frames(input: &str) -> impl Iterator<Item = SseFrame> + '_ {
    let mut lines = input.split('\n').peekable();
    std::iter::from_fn(move || {
        let mut event = None;
        let mut data_parts: Vec<&str> = Vec::new();

        loop {
            match lines.next() {
                Some(line) if line.starts_with(':') => continue,
                Some(line) if line.trim_end_matches('\r').is_empty() => {
                    if event.is_some() || !data_parts.is_empty() {
                        return Some(SseFrame {
                            event: event.take().unwrap_or_else(|| "message".into()),
                            data: data_parts.join("\n"),
                        });
                    }
                    continue;
                }
                Some(line) => {
                    let line = line.trim_end_matches('\r');
                    let (field, value) = if let Some(idx) = line.find(':') {
                        let v = if line.get(idx + 1..idx + 2) == Some(" ") {
                            &line[idx + 2..]
                        } else {
                            &line[idx + 1..]
                        };
                        (&line[..idx], v)
                    } else {
                        (line, "")
                    };
                    match field {
                        "event" => event = Some(value.to_string()),
                        "data" => data_parts.push(value),
                        _ => {}
                    }
                }
                None => {
                    if event.is_some() || !data_parts.is_empty() {
                        return Some(SseFrame {
                            event: event.take().unwrap_or_else(|| "message".into()),
                            data: data_parts.join("\n"),
                        });
                    }
                    return None;
                }
            }
        }
    })
}

// ---------------------------------------------------------------------------
// Anthropic raw wire types (deserialized from SSE data payloads)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
enum AnthropicRawEvent {
    #[serde(rename = "message_start")]
    MessageStart { message: RawMessage },
    #[serde(rename = "content_block_start")]
    ContentBlockStart {
        index: usize,
        content_block: RawContentBlock,
    },
    #[serde(rename = "content_block_delta")]
    ContentBlockDelta { index: usize, delta: RawDelta },
    #[serde(rename = "content_block_stop")]
    ContentBlockStop {
        #[allow(dead_code)]
        index: usize,
    },
    #[serde(rename = "message_delta")]
    MessageDelta {
        delta: RawMessageDelta,
        usage: Option<RawUsage>,
    },
    #[serde(rename = "message_stop")]
    MessageStop,
    #[serde(rename = "error")]
    Error { error: RawErrorBody },
}

#[derive(Debug, Deserialize)]
struct RawMessage {
    id: Option<String>,
    model: Option<String>,
    usage: Option<RawUsage>,
    #[allow(dead_code)]
    content: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct RawUsage {
    input_tokens: Option<u32>,
    output_tokens: Option<u32>,
    cache_read_input_tokens: Option<u32>,
    cache_creation_input_tokens: Option<u32>,
    /// Anthropic's current nested cache TTL breakdown. The flat 1h alias is
    /// retained for older proxies and fixtures.
    #[serde(default)]
    cache_creation: Option<RawCacheCreation>,
    /// Subset of `cache_creation_input_tokens` eligible for 1h TTL.
    #[serde(default)]
    cache_creation_input_tokens_1h: Option<u64>,
    /// Anthropic's nested thinking-token breakdown.
    #[serde(default)]
    output_tokens_details: Option<RawOutputTokensDetails>,
    /// OpenRouter billing fields may be attached to Anthropic usage deltas.
    #[serde(default)]
    cost: Option<f64>,
    #[serde(default)]
    is_byok: Option<bool>,
    #[serde(default)]
    cost_details: Option<crate::api::shared::openrouter_usage::OpenRouterCostDetails>,
}

#[derive(Debug, Deserialize)]
struct RawCacheCreation {
    #[serde(default)]
    ephemeral_1h_input_tokens: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct RawOutputTokensDetails {
    #[serde(default)]
    thinking_tokens: Option<u64>,
}

impl RawUsage {
    fn cache_write_1h_tokens(&self) -> Option<u64> {
        self.cache_creation
            .as_ref()
            .and_then(|cache| cache.ephemeral_1h_input_tokens)
            .or(self.cache_creation_input_tokens_1h)
    }

    fn reasoning_tokens(&self) -> Option<u64> {
        self.output_tokens_details
            .as_ref()
            .and_then(|details| details.thinking_tokens)
    }

    fn into_delta(self, is_openrouter: bool) -> AnthropicUsageDelta {
        let cache_write_1h_tokens = self.cache_write_1h_tokens();
        let reasoning_tokens = self.reasoning_tokens();
        let mut accounting = Usage::unknown();
        if is_openrouter {
            crate::api::shared::openrouter_usage::apply_openrouter_reported_cost(
                &mut accounting,
                &crate::api::shared::openrouter_usage::OpenRouterUsageAccounting {
                    cost: self.cost,
                    is_byok: self.is_byok,
                    cost_details: self.cost_details,
                },
            );
        }
        AnthropicUsageDelta {
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            cache_read_tokens: self.cache_read_input_tokens,
            cache_write_tokens: self.cache_creation_input_tokens,
            cache_write_1h_tokens,
            reasoning_tokens,
            cost: accounting.cost,
        }
    }

    fn into_usage(self, is_openrouter: bool) -> Result<Usage, ProviderError> {
        let cache_write = self.cache_creation_input_tokens.unwrap_or(0);
        let cache_write_1h = self.cache_write_1h_tokens();
        let reasoning_tokens = self.reasoning_tokens();
        if cache_write_1h.is_some_and(|tokens| tokens > u64::from(cache_write)) {
            return Err(ProviderError::StreamError(ProviderErrorSummary::sanitized(
                format!(
                    "cache_creation_input_tokens_1h ({}) exceeds cache_creation_input_tokens ({cache_write})",
                    cache_write_1h.unwrap_or(0)
                ),
            )));
        }
        if reasoning_tokens
            .is_some_and(|tokens| tokens > u64::from(self.output_tokens.unwrap_or(0)))
        {
            return Err(ProviderError::StreamError(ProviderErrorSummary::sanitized(
                format!(
                    "output_tokens_details.thinking_tokens ({}) exceeds output_tokens ({})",
                    reasoning_tokens.unwrap_or(0),
                    self.output_tokens.unwrap_or(0)
                ),
            )));
        }
        if self.input_tokens.is_some()
            || self.output_tokens.is_some()
            || self.cache_read_input_tokens.is_some()
            || self.cache_creation_input_tokens.is_some()
            || cache_write_1h.is_some()
            || reasoning_tokens.is_some()
        {
            let mut usage = Usage::reported(
                self.input_tokens.unwrap_or(0),
                self.output_tokens.unwrap_or(0),
                self.cache_read_input_tokens.unwrap_or(0),
                cache_write,
                cache_write_1h,
                reasoning_tokens,
            );
            if is_openrouter {
                crate::api::shared::openrouter_usage::apply_openrouter_reported_cost(
                    &mut usage,
                    &crate::api::shared::openrouter_usage::OpenRouterUsageAccounting {
                        cost: self.cost,
                        is_byok: self.is_byok,
                        cost_details: self.cost_details,
                    },
                );
            }
            Ok(usage)
        } else {
            Ok(Usage::unknown())
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
enum RawContentBlock {
    #[serde(rename = "text")]
    Text {
        #[allow(dead_code)]
        text: Option<String>,
    },
    #[serde(rename = "tool_use")]
    ToolUse {
        id: String,
        name: String,
        #[serde(default)]
        #[allow(dead_code)]
        input: serde_json::Value,
    },
    #[serde(rename = "thinking")]
    Thinking {
        thinking: Option<String>,
        signature: Option<String>,
    },
    #[serde(rename = "redacted_thinking")]
    RedactedThinking { data: String },
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
#[allow(clippy::enum_variant_names)] // names mirror Anthropic API delta types
enum RawDelta {
    #[serde(rename = "text_delta")]
    TextDelta { text: String },
    #[serde(rename = "input_json_delta")]
    InputJsonDelta { partial_json: String },
    #[serde(rename = "thinking_delta")]
    ThinkingDelta { thinking: String },
    #[serde(rename = "signature_delta")]
    SignatureDelta { signature: String },
}

#[derive(Debug, Deserialize)]
struct RawMessageDelta {
    stop_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawErrorBody {
    #[allow(dead_code)]
    r#type: Option<String>,
    message: Option<String>,
}

// ---------------------------------------------------------------------------
// Public AnthropicEvent enum
// ---------------------------------------------------------------------------

/// An Anthropic usage update, preserving field presence independently of value.
///
/// `None` leaves the accumulated value unchanged; `Some(0)` clears it. The
/// mapper validates the merged cache-write subset before committing any field.
/// A provider-reported cost (including zero) overrides the catalog total.
#[derive(Debug, Clone, Default)]
pub struct AnthropicUsageDelta {
    pub input_tokens: Option<u32>,
    pub output_tokens: Option<u32>,
    pub cache_read_tokens: Option<u32>,
    pub cache_write_tokens: Option<u32>,
    pub cache_write_1h_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
    pub cost: crate::stream::CostBreakdown,
}

impl AnthropicUsageDelta {
    fn apply(self, previous: &Usage) -> Result<Usage, ProviderError> {
        let mut merged = previous.clone();
        for (update, target) in [
            (self.input_tokens, &mut merged.input_tokens),
            (self.output_tokens, &mut merged.output_tokens),
            (self.cache_read_tokens, &mut merged.cache_read_tokens),
            (self.cache_write_tokens, &mut merged.cache_write_tokens),
        ] {
            if let Some(value) = update {
                *target = value;
                merged.reported = true;
            }
        }
        if let Some(value) = self.cache_write_1h_tokens {
            merged.cache_write_1h_tokens = Some(value);
            merged.reported = true;
        }
        if let Some(value) = self.reasoning_tokens {
            merged.reasoning_tokens = Some(value);
            merged.reported = true;
        }
        if merged
            .cache_write_1h_tokens
            .is_some_and(|value| value > u64::from(merged.cache_write_tokens))
        {
            return Err(ProviderError::StreamError(ProviderErrorSummary::sanitized(
                "cache_creation_input_tokens_1h exceeds merged cache_creation_input_tokens",
            )));
        }
        if merged
            .reasoning_tokens
            .is_some_and(|value| value > u64::from(merged.output_tokens))
        {
            return Err(ProviderError::StreamError(ProviderErrorSummary::sanitized(
                "output_tokens_details.thinking_tokens exceeds merged output_tokens",
            )));
        }
        if self.cost.total_from_provider {
            merged.cost = self.cost;
        }
        Ok(merged)
    }
}

/// A parsed Anthropic SSE event.
#[derive(Debug, Clone)]
pub enum AnthropicEvent {
    MessageStart {
        id: Option<String>,
        model: Option<String>,
        usage: Usage,
    },
    ContentBlockStart {
        index: usize,
        block_type: ContentBlockType,
    },
    ContentBlockDelta {
        index: usize,
        delta: DeltaData,
    },
    ContentBlockStop {
        index: usize,
    },
    MessageDelta {
        stop_reason: Option<String>,
        usage: AnthropicUsageDelta,
    },
    MessageStop,
    Error {
        message: Option<String>,
    },
}

/// Type of content block started.
#[derive(Debug, Clone)]
pub enum ContentBlockType {
    Text,
    ToolUse {
        id: String,
        name: String,
    },
    Thinking {
        thinking: String,
        signature: Option<String>,
    },
    RedactedThinking {
        data: String,
    },
}

/// Delta data from content_block_delta.
#[derive(Debug, Clone)]
pub enum DeltaData {
    Text { text: String },
    InputJson { partial_json: String },
    Thinking { thinking: String },
    Signature { signature: String },
}

impl AnthropicEvent {
    fn from_raw(raw: AnthropicRawEvent, is_openrouter: bool) -> Result<Self, ProviderError> {
        let event = match raw {
            AnthropicRawEvent::MessageStart { message } => {
                let usage = message
                    .usage
                    .map(|usage| usage.into_usage(is_openrouter))
                    .transpose()?
                    .unwrap_or_else(Usage::unknown);
                AnthropicEvent::MessageStart {
                    id: message.id,
                    model: message.model,
                    usage,
                }
            }
            AnthropicRawEvent::ContentBlockStart {
                index,
                content_block,
            } => {
                let block_type = match content_block {
                    RawContentBlock::Text { .. } => ContentBlockType::Text,
                    RawContentBlock::ToolUse { id, name, .. } => {
                        ContentBlockType::ToolUse { id, name }
                    }
                    RawContentBlock::Thinking {
                        thinking,
                        signature,
                    } => ContentBlockType::Thinking {
                        thinking: thinking.unwrap_or_default(),
                        signature,
                    },
                    RawContentBlock::RedactedThinking { data } => {
                        ContentBlockType::RedactedThinking { data }
                    }
                };
                AnthropicEvent::ContentBlockStart { index, block_type }
            }
            AnthropicRawEvent::ContentBlockDelta { index, delta } => {
                let delta_data = match delta {
                    RawDelta::TextDelta { text } => DeltaData::Text { text },
                    RawDelta::InputJsonDelta { partial_json } => {
                        DeltaData::InputJson { partial_json }
                    }
                    RawDelta::ThinkingDelta { thinking } => DeltaData::Thinking { thinking },
                    RawDelta::SignatureDelta { signature } => DeltaData::Signature { signature },
                };
                AnthropicEvent::ContentBlockDelta {
                    index,
                    delta: delta_data,
                }
            }
            AnthropicRawEvent::ContentBlockStop { index } => {
                AnthropicEvent::ContentBlockStop { index }
            }
            AnthropicRawEvent::MessageDelta { delta, usage } => AnthropicEvent::MessageDelta {
                stop_reason: delta.stop_reason,
                usage: usage
                    .map(|usage| usage.into_delta(is_openrouter))
                    .unwrap_or_default(),
            },
            AnthropicRawEvent::MessageStop => AnthropicEvent::MessageStop,
            AnthropicRawEvent::Error { error } => AnthropicEvent::Error {
                message: error.message,
            },
        };
        Ok(event)
    }
}

// ---------------------------------------------------------------------------
// Stateful event mapper: AnthropicEvent ->AssistantStreamEvent
// ---------------------------------------------------------------------------

/// Tracks content block state and accumulates the final message.
/// How one tool actually went out on this dispatch (task 20.11): only a
/// dispatched prefer-strict tool qualifies the source's strict-limit
/// downgrade.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StrictToolDisposition {
    NotStrict,
    StrictPrefer,
    StrictRequire,
}

/// OAuth projects only known tool-name fields; arguments, schemas and the
/// canonical transcript keep their original spelling and contents.
fn oauth_tool_name(name: &str) -> &str {
    [
        "Read",
        "Write",
        "Edit",
        "Bash",
        "Grep",
        "Glob",
        "AskUserQuestion",
        "EnterPlanMode",
        "ExitPlanMode",
        "KillShell",
        "NotebookEdit",
        "Skill",
        "Task",
        "TaskOutput",
        "TodoWrite",
        "WebFetch",
        "WebSearch",
    ]
    .into_iter()
    .find(|known| known.eq_ignore_ascii_case(name))
    .unwrap_or(name)
}

fn project_oauth_tool_names(body: &mut serde_json::Value) {
    fn project_name(tool: &mut serde_json::Value) {
        if let Some(name) = tool.get("name").and_then(serde_json::Value::as_str) {
            let name = oauth_tool_name(name).to_owned();
            tool["name"] = name.into();
        }
    }
    if let Some(tools) = body
        .get_mut("tools")
        .and_then(serde_json::Value::as_array_mut)
    {
        for tool in tools {
            project_name(tool);
        }
    }
    if let Some(messages) = body
        .get_mut("messages")
        .and_then(serde_json::Value::as_array_mut)
    {
        for message in messages {
            if let Some(blocks) = message
                .get_mut("content")
                .and_then(serde_json::Value::as_array_mut)
            {
                for block in blocks {
                    match block.get("type").and_then(serde_json::Value::as_str) {
                        Some("tool_use") => project_name(block),
                        Some("tool_removal") => project_name(&mut block["tool"]),
                        Some("tool_addition") => project_name(&mut block["tool"]["definition"]),
                        _ => {}
                    }
                }
            }
        }
    }
}

struct CompiledAnthropicRequest {
    body: serde_json::Value,
    message_threads: bool,
    provider_thinking_level: Option<String>,
    preferred_strict_names: Vec<String>,
    strict_tools: Vec<crate::message::ToolDef>,
}

fn preferred_strict_names(tools: &[crate::message::ToolDef]) -> Vec<String> {
    tools
        .iter()
        .filter(|tool| {
            matches!(
                tool.constrained_sampling,
                Some(
                    crate::constrained_sampling::ConstrainedSampling::JsonSchema {
                        strict: crate::constrained_sampling::StrictPreference::Prefer,
                    }
                )
            )
        })
        .map(|tool| tool.name.clone())
        .collect()
}

pub struct AnthropicMapper {
    snapshot: crate::stream::ProducerSnapshot,
    partial: AssistantMessage,
    started: bool,
    /// Trusted declarations of the strict-dispatched tools on this call
    /// (task 20.11): their returned arguments normalize nulls back onto the
    /// original schema at finalization.
    strict_tools: std::collections::HashMap<String, crate::message::ToolDef>,
    oauth_tool_names: Vec<String>,
    blocks: Vec<BlockState>,
    /// Raw indices stay active until their matching stop; canonical slots
    /// remain after closure so duplicate active indices advance in order.
    transport_indices: Vec<Option<usize>>,
    saw_done: bool,
    defer_terminal: bool,
    pending_terminal: bool,
    model_info: Option<crate::model_info::ModelInfo>,
}

enum BlockState {
    Text {
        text: String,
    },
    ToolUse {
        id: String,
        name: String,
        partial_json: String,
        draft: crate::streaming_json::text::DraftText,
        closed: bool,
    },
    Thinking {
        thinking: String,
    },
    RedactedThinking,
}

impl Default for AnthropicMapper {
    fn default() -> Self {
        Self::new()
    }
}

impl AnthropicMapper {
    fn process_transport(
        &mut self,
        event: TransportParsedEvent,
    ) -> Vec<Result<AssistantStreamEvent, ProviderError>> {
        if self.saw_done {
            return Vec::new();
        }
        match event {
            TransportParsedEvent::Fallback { index } => {
                // A fallback marker creates no canonical content or block
                // association, even when a later block reuses its index.
                let _ = index;
                if self.partial.content.is_empty() {
                    Vec::new()
                } else {
                    self.saw_done = true;
                    let cause = ProviderError::StreamError(ProviderErrorSummary::attested_static(
                        "Anthropic performed an unsupported mid-output model fallback",
                    ));
                    vec![Err(self.failure(cause))]
                }
            }
            TransportParsedEvent::Public(ParsedEvent::Valid(mut event)) => {
                let stopping = matches!(&event, AnthropicEvent::ContentBlockStop { .. });
                match &mut event {
                    AnthropicEvent::ContentBlockStart { index, .. } => {
                        let canonical = self.blocks.len();
                        self.transport_indices.push(Some(*index));
                        *index = canonical;
                    }
                    AnthropicEvent::ContentBlockDelta { index, .. }
                    | AnthropicEvent::ContentBlockStop { index } => {
                        let Some(canonical) = self
                            .transport_indices
                            .iter()
                            .position(|raw| *raw == Some(*index))
                        else {
                            return Vec::new();
                        };
                        if stopping {
                            self.transport_indices[canonical] = None;
                        }
                        *index = canonical;
                    }
                    _ => {}
                }
                self.process(event)
            }
            TransportParsedEvent::Public(ParsedEvent::UsageError(error)) => {
                vec![Err(self.failure(error))]
            }
            TransportParsedEvent::Public(ParsedEvent::Malformed { event_type, .. }) => {
                let cause = ProviderError::StreamError(ProviderErrorSummary::sanitized(format!(
                    "malformed Anthropic SSE event '{event_type}'"
                )));
                vec![Err(self.failure(cause))]
            }
        }
    }

    pub(crate) fn set_snapshot(&mut self, snapshot: crate::stream::ProducerSnapshot) {
        self.snapshot = snapshot;
        self.snapshot.record(&self.partial);
    }

    pub fn process(
        &mut self,
        event: AnthropicEvent,
    ) -> Vec<Result<AssistantStreamEvent, ProviderError>> {
        let events = self.process_inner(event);
        self.snapshot.record(&self.partial);
        events
    }

    /// Hold `message_stop` until the source reaches EOF so raw observers see
    /// every provider frame before the canonical Done event is published.
    pub(crate) fn with_deferred_terminal(mut self) -> Self {
        self.defer_terminal = true;
        self
    }

    pub(crate) fn has_pending_terminal(&self) -> bool {
        self.pending_terminal
    }

    /// Publish the single deferred Done after the source has reached EOF.
    pub(crate) fn flush_pending_terminal(
        &mut self,
    ) -> Vec<Result<AssistantStreamEvent, ProviderError>> {
        if self.saw_done || !self.pending_terminal {
            return Vec::new();
        }
        self.pending_terminal = false;
        self.saw_done = true;
        if let Some(model_info) = &self.model_info {
            model_info.apply_response_cost(&mut self.partial);
        }
        if matches!(
            self.partial.stop_reason,
            StopReason::Stop | StopReason::ToolUse
        ) && self
            .blocks
            .iter()
            .any(|block| matches!(block, BlockState::ToolUse { closed: false, .. }))
        {
            return vec![Err(self.failure(ProviderError::StreamError(
                ProviderErrorSummary::attested_static(
                    "Anthropic completed with an unfinished tool block",
                ),
            )))];
        }
        vec![Ok(AssistantStreamEvent::Done {
            reason: self.partial.stop_reason,
            message: self.partial.clone(),
        })]
    }

    pub(crate) fn failure(&self, cause: ProviderError) -> ProviderError {
        self.snapshot
            .failure(cause.with_partial(self.partial.clone()))
    }

    pub fn new() -> Self {
        Self::new_for_provider("anthropic")
    }

    fn new_for_provider(provider_id: &str) -> Self {
        Self {
            snapshot: crate::stream::ProducerSnapshot::default(),
            partial: empty_assistant_message(provider_id),
            started: false,
            strict_tools: std::collections::HashMap::new(),
            oauth_tool_names: Vec::new(),
            blocks: Vec::new(),
            transport_indices: Vec::new(),
            saw_done: false,
            defer_terminal: false,
            pending_terminal: false,
            model_info: None,
        }
    }

    pub(crate) fn set_model_info(&mut self, model_info: Option<crate::model_info::ModelInfo>) {
        self.model_info = model_info;
    }

    fn take_start(&mut self) -> Option<AssistantStreamEvent> {
        (!std::mem::replace(&mut self.started, true)).then(|| AssistantStreamEvent::Start {
            partial: self.partial.clone(),
        })
    }

    /// Record the strict-dispatched tools of this call (task 20.11,
    /// V-34): their returned arguments normalize per the original trusted
    /// schema at block end.
    pub(crate) fn set_strict_tools(&mut self, tools: Vec<crate::message::ToolDef>) {
        self.strict_tools = tools
            .into_iter()
            .map(|tool| (tool.name.clone(), tool))
            .collect();
    }

    /// Seed message-level diagnostics (task 20.11, V-34/V-36): the recorded
    /// strict downgrade rides the message from Start through the terminal.
    pub(crate) fn seed_diagnostics(
        &mut self,
        diagnostics: Vec<crate::stream::AssistantDiagnostic>,
    ) {
        self.partial.diagnostics.extend(diagnostics);
    }

    /// Process one Anthropic event, returning zero or more stream events.
    fn process_inner(
        &mut self,
        event: AnthropicEvent,
    ) -> Vec<Result<AssistantStreamEvent, ProviderError>> {
        if self.saw_done {
            return Vec::new();
        }
        if self.pending_terminal
            && !matches!(
                event,
                AnthropicEvent::MessageDelta { .. }
                    | AnthropicEvent::MessageStop
                    | AnthropicEvent::Error { .. }
            )
        {
            return Vec::new();
        }
        match event {
            AnthropicEvent::MessageStart { id, model, usage } => {
                self.partial.response_id = id;
                if let Some(m) = model {
                    if self.partial.model.is_empty() {
                        self.partial.model = m;
                    } else {
                        self.partial.response_model = Some(m);
                    }
                }
                self.partial.usage = usage;
                if let Some(model_info) = &self.model_info {
                    model_info.apply_response_cost(&mut self.partial);
                }
                self.take_start().map(Ok).into_iter().collect()
            }
            AnthropicEvent::ContentBlockStart {
                index: _,
                block_type,
            } => {
                let content_index = self.blocks.len();
                match block_type {
                    ContentBlockType::Text => {
                        self.blocks.push(BlockState::Text {
                            text: String::new(),
                        });
                        self.partial.content.push(AssistantContent::Text {
                            text: String::new(),
                            signature: None,
                        });
                        vec![Ok(AssistantStreamEvent::TextStart {
                            content_index,
                            partial: self.partial.clone(),
                        })]
                    }
                    ContentBlockType::ToolUse { id, name } => {
                        let name = self
                            .oauth_tool_names
                            .iter()
                            .find(|declared| declared.eq_ignore_ascii_case(&name))
                            .cloned()
                            .unwrap_or(name);
                        self.blocks.push(BlockState::ToolUse {
                            id: id.clone(),
                            name: name.clone(),
                            partial_json: String::new(),
                            draft: Default::default(),
                            closed: false,
                        });
                        self.partial.content.push(AssistantContent::ToolCall {
                            tool_call: ToolCall {
                                id,
                                name,
                                arguments: String::new(),
                                namespace: None,
                                arguments_error: None,
                                signature: None,
                            },
                        });
                        vec![Ok(AssistantStreamEvent::ToolCallStart {
                            content_index,
                            partial: self.partial.clone(),
                        })]
                    }
                    ContentBlockType::Thinking {
                        thinking,
                        signature,
                    } => {
                        self.blocks.push(BlockState::Thinking {
                            thinking: thinking.clone(),
                        });
                        self.partial.content.push(AssistantContent::Thinking {
                            thinking,
                            signature,
                        });
                        vec![Ok(AssistantStreamEvent::ThinkingStart {
                            content_index,
                            partial: self.partial.clone(),
                        })]
                    }
                    ContentBlockType::RedactedThinking { data } => {
                        self.blocks.push(BlockState::RedactedThinking);
                        self.partial
                            .content
                            .push(AssistantContent::RedactedThinking { data });
                        Vec::new()
                    }
                }
            }
            AnthropicEvent::ContentBlockDelta { index, delta } => {
                // Address the block by its upstream index with safe `get_mut`
                // instead of `blocks.len() - 1`, which underflows when a delta
                // arrives before any block start and mutates the wrong block on
                // out-of-order or interleaved indices. A delta for a block that
                // was never started is ignored rather than panicked on.
                if self.blocks.get(index).is_none() {
                    return Vec::new();
                }
                let content_index = index;
                match delta {
                    DeltaData::Text { text } => {
                        if let Some(BlockState::Text { text: acc }) = self.blocks.get_mut(index) {
                            acc.push_str(&text);
                        }
                        if let Some(AssistantContent::Text { text: acc, .. }) =
                            self.partial.content.get_mut(index)
                        {
                            acc.push_str(&text);
                        }
                        vec![Ok(AssistantStreamEvent::TextDelta {
                            content_index,
                            delta: text,
                            partial: self.partial.clone(),
                        })]
                    }
                    DeltaData::InputJson { partial_json } => {
                        if let Some(AssistantContent::ToolCall { tool_call }) =
                            self.partial.content.get_mut(index)
                        {
                            tool_call.arguments.push_str(&partial_json);
                        }
                        let partial = if let Some(BlockState::ToolUse {
                            partial_json: acc,
                            draft,
                            ..
                        }) = self.blocks.get_mut(index)
                        {
                            acc.push_str(&partial_json);
                            crate::stream::ToolCallDeltaPartial::from_append(
                                &mut self.partial,
                                content_index,
                                draft,
                                &partial_json,
                            )
                        } else {
                            self.partial.clone().into()
                        };
                        vec![Ok(AssistantStreamEvent::ToolCallDelta {
                            content_index,
                            delta: partial_json,
                            partial,
                        })]
                    }
                    DeltaData::Thinking { thinking } => {
                        if let Some(BlockState::Thinking { thinking: acc }) =
                            self.blocks.get_mut(index)
                        {
                            acc.push_str(&thinking);
                        }
                        if let Some(AssistantContent::Thinking { thinking: acc, .. }) =
                            self.partial.content.get_mut(index)
                        {
                            acc.push_str(&thinking);
                        }
                        vec![Ok(AssistantStreamEvent::ThinkingDelta {
                            content_index,
                            delta: thinking,
                            partial: self.partial.clone(),
                        })]
                    }
                    DeltaData::Signature { signature } => {
                        if let Some(AssistantContent::Thinking { signature: acc, .. }) =
                            self.partial.content.get_mut(index)
                        {
                            acc.get_or_insert_default().push_str(&signature);
                        }
                        Vec::new()
                    }
                }
            }
            AnthropicEvent::ContentBlockStop { index } => {
                let content_index = index;
                match self.blocks.get_mut(index) {
                    Some(BlockState::Text { text }) => {
                        let content = text.clone();
                        vec![Ok(AssistantStreamEvent::TextEnd {
                            content_index,
                            content,
                            partial: self.partial.clone(),
                        })]
                    }
                    Some(BlockState::ToolUse {
                        id,
                        name,
                        partial_json,
                        draft,
                        closed,
                    }) => {
                        *closed = true;
                        *draft = Default::default();
                        // Final textual arguments are parsed once at block
                        // end: empty normalizes to `{}`, repairable escapes
                        // stay literal, anything else keeps the owned raw
                        // text plus `arguments_error` (AIR-048).
                        let (mut arguments, arguments_error) =
                            ToolCall::finalize_text_arguments(partial_json.clone());
                        // Strict-dispatched tools (task 20.11): the strict
                        // wire may answer an explicit null where the original
                        // trusted schema declared an optional non-nullable
                        // position; normalize back onto the original schema.
                        if arguments_error.is_none()
                            && let Some(tool) = self.strict_tools.get(name)
                            && let Ok(parsed) =
                                serde_json::from_str::<serde_json::Value>(&arguments)
                        {
                            let mut normalized = parsed;
                            crate::constrained_sampling::normalize_wire_arguments_nulls(
                                &tool.input_schema,
                                &mut normalized,
                            );
                            arguments = serde_json::to_string(&normalized).unwrap_or(arguments);
                        }
                        let tool_call = ToolCall {
                            id: id.clone(),
                            name: name.clone(),
                            arguments: arguments.clone(),
                            namespace: None,
                            arguments_error,
                            signature: None,
                        };
                        // Update the partial message's tool call with final arguments
                        if let Some(AssistantContent::ToolCall { tool_call: tc }) =
                            self.partial.content.get_mut(index)
                        {
                            tc.arguments = arguments;
                            tc.arguments_error = tool_call.arguments_error.clone();
                        }
                        vec![Ok(AssistantStreamEvent::ToolCallEnd {
                            content_index,
                            tool_call,
                            partial: self.partial.clone(),
                        })]
                    }
                    Some(BlockState::Thinking { thinking }) => {
                        let content = thinking.clone();
                        vec![Ok(AssistantStreamEvent::ThinkingEnd {
                            content_index,
                            content,
                            partial: self.partial.clone(),
                        })]
                    }
                    Some(BlockState::RedactedThinking) | None => Vec::new(),
                }
            }
            AnthropicEvent::MessageDelta { stop_reason, usage } => {
                let usage = match usage.apply(&self.partial.usage) {
                    Ok(usage) => usage,
                    Err(error) => {
                        self.saw_done = true;
                        return vec![Err(self.failure(error))];
                    }
                };
                if let Some(reason) = stop_reason.as_ref().filter(|reason| !reason.is_empty()) {
                    self.partial.raw_stop_reason = Some(reason.clone());
                    self.partial.stop_reason = map_stop_reason(Some(reason));
                }
                self.partial.usage = usage;
                if let Some(model_info) = &self.model_info {
                    model_info.apply_response_cost(&mut self.partial);
                }
                // message_delta doesn't emit a stream event; Done comes from message_stop
                Vec::new()
            }
            AnthropicEvent::MessageStop => {
                self.pending_terminal = true;
                if self.defer_terminal {
                    Vec::new()
                } else {
                    self.flush_pending_terminal()
                }
            }
            AnthropicEvent::Error { message: _ } => {
                // Preserve state that did not produce a public event (usage,
                // opaque content or signatures), alongside the typed cause.
                self.saw_done = true;
                vec![Err(self.failure(ProviderError::StreamError(
                    ProviderErrorSummary::attested_static(ANTHROPIC_STREAM_ERROR),
                )))]
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Stop reason mapping
// ---------------------------------------------------------------------------

fn map_stop_reason(raw: Option<&str>) -> StopReason {
    match raw {
        Some("end_turn") | Some("stop_sequence") | Some("pause_turn") => StopReason::Stop,
        Some("max_tokens") => StopReason::Length,
        Some("tool_use") => StopReason::ToolUse,
        Some("refusal") | Some("sensitive") => StopReason::Error,
        _ => StopReason::Error,
    }
}

fn empty_assistant_message(provider_id: &str) -> AssistantMessage {
    AssistantMessage {
        projection: None,
        content: Vec::new(),
        api: crate::ApiKind::Anthropic,
        provider: provider_id.into(),
        model: String::new(),
        response_model: None,
        wire: Some(crate::model_info::WireApi::AnthropicMessages),
        response_id: None,
        usage: Usage::default(),
        stop_reason: StopReason::Pending,
        error_message: None,
        timestamp_ms: crate::time::now_ms(),
        diagnostics: Vec::new(),
        duration_ms: None,
        raw_stop_reason: None,
        provider_thinking_level: None,
        deferred: None,
    }
}

// ---------------------------------------------------------------------------

/// Required tags for the pinned Anthropic OAuth protocol. Header-owned bearer
/// auth and proxy credentials do not select this protocol.
const CLAUDE_CODE_USER_AGENT: &str = "claude-cli/2.1.322";

/// Neutral public text substituted for the raw upstream Anthropic
/// `error.message`. A proxy may echo credential material or request fragments
/// in an error frame, so the raw value is never placed in a persisted session
/// or a public event. Mirrors the dedicated Codex path.
const ANTHROPIC_STREAM_ERROR: &str = "anthropic stream error";

/// Native thinking display (pi `thinkingDisplay`): the enabled default is
/// `summarized` so newer models behave like Claude 4 (whose API default is
/// also summarized).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnthropicThinkingDisplay {
    Summarized,
    Detailed,
}

impl AnthropicThinkingDisplay {
    fn wire_str(self) -> &'static str {
        match self {
            Self::Summarized => "summarized",
            Self::Detailed => "detailed",
        }
    }
}

/// Native `tool_choice` (pi `toolChoice`): the three bare modes plus the
/// named forced tool, which has no neutral equivalent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AnthropicToolChoice {
    Auto,
    Any,
    None_,
    Named(String),
}

/// Typed native options for one direct/native dispatch (task 20.39, pi
/// `AnthropicOptions`). The tri-state `thinking_enabled` keeps omitted,
/// disabled and enabled distinct: omitted falls through to the neutral
/// request intent, `Some(false)` projects the typed `disabled` thinking
/// block on reasoning models, `Some(true)` takes the native budget default.
/// `thinking_budget_tokens` follows the source `|| 1024` semantics (a zero
/// or missing budget on enabled thinking sends 1024).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AnthropicMessagesOptions {
    pub thinking_enabled: Option<bool>,
    pub thinking_budget_tokens: Option<u64>,
    pub thinking_display: Option<AnthropicThinkingDisplay>,
    /// Native effort (adaptive thinking only): typed preflight rejects
    /// levels the model's thinking map does not resolve.
    pub effort: Option<crate::model_info::ThinkingLevel>,
    /// Interleaved-thinking beta header; defaults to `true`, adaptive
    /// thinking models ignore it entirely.
    pub interleaved_thinking: Option<bool>,
    pub tool_choice: Option<AnthropicToolChoice>,
    simple: bool,
}

impl AnthropicMessagesOptions {
    /// The neutral simple entry (task 20.39): only the neutral tool choice
    /// maps; thinking keeps the omitted tri-state so the neutral request
    /// intent (and its level-budget policy) drives the wire.
    pub fn from_simple(simple: &crate::api::contract::SimpleOptions) -> Self {
        Self {
            thinking_enabled: None,
            thinking_budget_tokens: None,
            thinking_display: None,
            effort: None,
            interleaved_thinking: None,
            tool_choice: simple.tool_choice.map(|choice| match choice {
                crate::api::contract::SimpleToolChoice::Auto => AnthropicToolChoice::Auto,
                crate::api::contract::SimpleToolChoice::None => AnthropicToolChoice::None_,
            }),
            simple: true,
        }
    }

    pub fn is_simple(&self) -> bool {
        self.simple
    }
}

/// Anthropic Messages wire adapter.
///
/// The adapter owns request-scoped native options and the protocol state used
/// to compile and dispatch one call. The registered provider profile remains
/// an immutable route/catalog/auth description; each entry point constructs a
/// fresh adapter from that profile.
#[derive(Clone)]
pub struct AnthropicMessagesWireAdapter {
    provider_id: String,
    default_base_url: String,
    models: Vec<ModelInfo>,
    headers: crate::api::shared::headers::ProviderHeaders,
    auth_invalid_policy: AuthInvalidPolicy,
    direct_oauth_beta: bool,
    beta_messages_query: bool,
    copilot_headers: bool,
    client: Arc<crate::http::HttpClient>,
    federation: crate::auth::anthropic_federation::FederationCache,
    native_options: Option<AnthropicMessagesOptions>,
}

impl AnthropicMessagesWireAdapter {
    /// Construct a neutral adapter from an Anthropic provider profile.
    pub fn new(provider: AnthropicRouteContext) -> Self {
        Self::from_profile(provider, None)
    }

    /// Construct a per-call adapter with explicit native options.
    pub fn with_options(
        provider: AnthropicRouteContext,
        options: AnthropicMessagesOptions,
    ) -> Self {
        Self::from_profile(provider, Some(options))
    }

    fn from_profile(
        provider: AnthropicRouteContext,
        native_options: Option<AnthropicMessagesOptions>,
    ) -> Self {
        Self {
            provider_id: provider.provider_id,
            default_base_url: provider.default_base_url,
            models: provider.models,
            headers: provider.headers,
            auth_invalid_policy: provider.auth_invalid_policy,
            direct_oauth_beta: provider.direct_oauth_beta,
            beta_messages_query: provider.beta_messages_query,
            copilot_headers: provider.copilot_headers,
            client: provider.client,
            federation: provider.federation,
            native_options,
        }
    }
}

impl AnthropicMessagesWireAdapter {
    /// Project one tool declaration onto the Anthropic wire (task 20.11,
    /// V-34/AIR-040), returning the disposition for downgrade
    /// qualification.
    ///
    /// A `json_schema` tool on a strict-capable wire projects `strict: true`
    /// with the converted private wire schema (a clone; the trusted
    /// declaration is never modified). `Prefer` with an unconvertible schema
    /// — or on a wire without strict support — stays non-strict; `Require`
    /// fails typed before any dispatch. Tools without constrained sampling
    /// project their trusted schema unchanged.
    fn project_wire_tool(
        &self,
        tool: &crate::message::ToolDef,
        supports_strict: bool,
        disable_preferred_strict: bool,
    ) -> Result<(serde_json::Value, StrictToolDisposition), crate::provider::ProviderError> {
        use crate::constrained_sampling::{
            AnthropicStrictKeywordAdmission, resolve_json_schema_strict_sampling,
        };
        let strict = if disable_preferred_strict
            && matches!(
                &tool.constrained_sampling,
                Some(
                    crate::constrained_sampling::ConstrainedSampling::JsonSchema {
                        strict: crate::constrained_sampling::StrictPreference::Prefer,
                    }
                ),
            ) {
            // The rebuilt downgrade variant removes only prefer-strict;
            // require stays strict (V-34).
            None
        } else {
            resolve_json_schema_strict_sampling(
                tool,
                supports_strict,
                &AnthropicStrictKeywordAdmission,
            )
            .map_err(|error| {
                crate::provider::ProviderError::Config(
                    crate::provider::ProviderErrorSummary::sanitized(error.detail()),
                )
            })?
        };
        let disposition = match (&tool.constrained_sampling, strict) {
            (
                Some(crate::constrained_sampling::ConstrainedSampling::JsonSchema {
                    strict: crate::constrained_sampling::StrictPreference::Prefer,
                }),
                Some(true),
            ) => StrictToolDisposition::StrictPrefer,
            (
                Some(crate::constrained_sampling::ConstrainedSampling::JsonSchema {
                    strict: crate::constrained_sampling::StrictPreference::Require,
                }),
                Some(true),
            ) => StrictToolDisposition::StrictRequire,
            _ => StrictToolDisposition::NotStrict,
        };
        let mut input_schema = if strict == Some(true) {
            crate::constrained_sampling::make_strict_json_schema(
                &tool.input_schema,
                &AnthropicStrictKeywordAdmission,
            )
            .expect("resolve succeeded so the conversion succeeds")
        } else {
            // Anthropic accepts object declarations with these root fields.
            // Keep nested schema keywords and the definitions they resolve against.
            let mut projected = serde_json::json!({"type": "object"});
            for key in [
                "properties",
                "required",
                "additionalProperties",
                "$schema",
                "$defs",
                "definitions",
            ] {
                if let Some(value) = tool.input_schema.get(key)
                    && (!matches!(key, "properties" | "required") || !value.is_null())
                {
                    projected[key] = value.clone();
                }
            }
            projected
        };
        let schema = input_schema
            .as_object_mut()
            .expect("projected tool schema is an object");
        schema
            .entry("properties")
            .or_insert_with(|| serde_json::json!({}));
        schema
            .entry("required")
            .or_insert_with(|| serde_json::json!([]));
        let mut wire = serde_json::json!({
            "name": tool.name,
            "description": tool.description,
            "input_schema": input_schema,
        });
        if strict == Some(true) {
            wire["strict"] = serde_json::Value::Bool(true);
        }
        Ok((wire, disposition))
    }

    /// Compile the current tool declarations for one dispatch (task 20.11):
    /// the wire tool list, whether any prefer-strict tool actually went out
    /// strict (the 400 downgrade is qualified by this fact), and the
    /// trusted schemas of strict-dispatched tools (returned-argument null
    /// normalization).
    fn compile_wire_tools(
        &self,
        current_tools: &[crate::message::ToolDef],
        supports_strict: bool,
        eager_input: bool,
        disable_preferred_strict: bool,
    ) -> Result<
        (Vec<serde_json::Value>, bool, Vec<crate::message::ToolDef>),
        crate::provider::ProviderError,
    > {
        let mut tools = Vec::with_capacity(current_tools.len());
        let mut has_preferred_strict = false;
        let mut strict_tools = Vec::new();
        for tool in current_tools {
            let (mut wire, disposition) =
                self.project_wire_tool(tool, supports_strict, disable_preferred_strict)?;
            if eager_input {
                wire["eager_input_streaming"] = true.into();
            }
            match disposition {
                StrictToolDisposition::StrictPrefer => has_preferred_strict = true,
                StrictToolDisposition::StrictRequire | StrictToolDisposition::NotStrict => {}
            }
            if wire.get("strict") == Some(&serde_json::Value::Bool(true)) {
                strict_tools.push(tool.clone());
            }
            tools.push(wire);
        }
        Ok((tools, has_preferred_strict, strict_tools))
    }

    /// Build the Anthropic Messages API request body.
    ///
    /// Emits `cache_control` markers when the selected model advertises
    /// `supports_cache_control`, the request does not disable caching
    /// (`CacheRetention::Disabled`). `None` preserves the provider default,
    /// which is the ordinary ephemeral marker used by `Short`. Markers
    /// land on the system prompt and the eligible final block of a trailing
    /// user or system message. The last real request-level
    /// tool definition carries a marker only when the resolved compatibility
    /// also permits cache control on tools; inline additions and the deferred
    /// placeholder do not inherit that breakpoint.
    /// TTL `"1h"` is used only when the model also advertises
    /// `supports_long_cache_retention`, resolved compatibility permits long
    /// retention, and the request retention is `Long`.
    /// Applies the current session preference for strict tools and explicit
    /// model/call beta options. This preview returns the full request and
    /// does not execute callbacks or reserve a server-side thread.
    pub fn build_request_body(
        &self,
        request: &Request,
    ) -> Result<serde_json::Value, crate::provider::ProviderError> {
        let mut compiled = self.build_request_body_variant(
            request,
            strict_tool_limits::has_exceeded(request.session_id.as_deref()),
            false,
        )?;
        let model_id = request
            .model
            .split_once(':')
            .map_or(request.model.as_str(), |(_, id)| id);
        let configured_beta =
            anthropic_beta_option(request.callbacks.chat_headers()).or_else(|| {
                self.models
                    .iter()
                    .find(|model| model.id == model_id)
                    .and_then(|model| anthropic_beta_option(&model.headers))
            });
        apply_configured_beta(&mut compiled.body, configured_beta);
        Ok(compiled.body)
    }

    /// The variant-aware body compiler (task 20.11): the wire body plus the
    /// downgrade qualification fact (whether any prefer-strict tool actually
    /// went out strict) and the trusted declarations of strict-dispatched
    /// tools (returned-argument null normalization).
    fn build_request_body_variant(
        &self,
        request: &Request,
        disable_preferred_strict: bool,
        oauth: bool,
    ) -> Result<CompiledAnthropicRequest, crate::provider::ProviderError> {
        let model_id = request
            .model
            .split_once(':')
            .map(|(_, id)| id)
            .unwrap_or(&request.model);

        // Resolve cache-control policy for this model+request combination.
        let cache_enabled = request.cache_retention != CacheRetention::Disabled;
        let model_caps = self.models.iter().find(|m| m.id == model_id);
        let compat = model_caps
            .and_then(|model| match &model.compat {
                WireCompat::AnthropicMessages(compat) => Some(compat),
                _ => None,
            })
            .cloned()
            .unwrap_or(AnthropicMessagesCompat {
                supports_eager_tool_input_streaming: false,
                force_adaptive_thinking: false,
                supports_temperature: true,
                supports_strict_tools: false,
                supports_mid_convo_system_messages: false,
                supports_mid_convo_tool_changes: false,
                ..Default::default()
            });
        let supports_cache = model_caps
            .map(|m| m.capabilities.supports_cache_control)
            .unwrap_or(false);
        let emit_cache = cache_enabled && supports_cache;
        let use_long_ttl = emit_cache
            && request.cache_retention == CacheRetention::Long
            && compat.supports_long_cache_retention
            && model_caps
                .map(|m| m.capabilities.supports_long_cache_retention)
                .unwrap_or(false);

        let native = self.native_options.as_ref();
        let simple = native.is_some_and(AnthropicMessagesOptions::is_simple);
        let native_enabled = native
            .and_then(|options| options.thinking_enabled)
            .or_else(|| simple.then_some(request.thinking.enabled));
        let neutral_enabled = request.thinking.enabled || native_enabled == Some(true);
        let thinking_disabled = native_enabled == Some(false)
            && model_caps.is_some_and(|model| {
                model.capabilities.supports_thinking
                    && model
                        .thinking_level_map
                        .resolve(crate::ThinkingLevel::None)
                        .is_ok()
            });
        let managed_effort = compat.supports_mid_convo_effort && !thinking_disabled;
        let adaptive_effort = if managed_effort
            || (neutral_enabled && !thinking_disabled && compat.force_adaptive_thinking)
        {
            if let Some(level) = native.and_then(|options| options.effort) {
                model_caps
                    .map(|model| model.thinking_level_map.resolve(level))
                    .transpose()
                    .map_err(|_| ProviderError::Config(ProviderErrorSummary::sanitized(format!(
                        "anthropic-messages native options reject unsupported thinking level {level:?}"
                    ))))?
                    .flatten()
            } else if (simple || (managed_effort && native.is_none()))
                && request.thinking.enabled
                && compat.force_adaptive_thinking
            {
                // The neutral adaptive entry maps its selected level to native
                // effort; explicit source mappings precede the source defaults.
                let mapped = model_caps.and_then(|model| {
                    match model.thinking_level_map.mapping(request.thinking.level) {
                        crate::model_info::ThinkingLevelMapping::Mapped(value) => {
                            Some(value.clone())
                        }
                        _ => None,
                    }
                });
                Some(mapped.unwrap_or_else(|| {
                    match request.thinking.level {
                        crate::ThinkingLevel::Minimal | crate::ThinkingLevel::Low => "low",
                        crate::ThinkingLevel::Medium => "medium",
                        _ => "high",
                    }
                    .into()
                }))
            } else {
                None
            }
        } else {
            None
        };
        let provider_thinking_level =
            managed_effort.then(|| adaptive_effort.clone().unwrap_or_else(|| "high".into()));

        let cache_marker = if use_long_ttl {
            serde_json::json!({"type": "ephemeral", "ttl": "1h"})
        } else {
            serde_json::json!({"type": "ephemeral"})
        };

        let selected_model = self.models.iter().find(|model| model.id == model_id);
        let projection = crate::transcript::compile_request_projection(
            request,
            &self.provider_id,
            selected_model,
            crate::WireApi::AnthropicMessages,
        )?;
        let transcript = projection.transcript.as_ref();
        let system_prompt = crate::transcript::get_initial_system_message(transcript.messages())
            .map(crate::transcript::system_message_text)
            .unwrap_or_default();
        let current_tools = crate::transcript::get_current_tools(transcript.messages());
        // Native tool changes (task 20.39, pi `nativeToolChanges`): the
        // request-level tool list stays the initial active set plus the
        // deferred placeholder; later tools arrive by value in
        // `tool_addition` blocks (same-name redefinitions included) and
        // withdrawals as `tool_removal` references.
        let initial_tools = crate::transcript::get_initial_system_message(transcript.messages())
            .map(|head| head.tools_added.clone())
            .unwrap_or_default();
        let native_tool_changes = compat.supports_mid_convo_system_messages
            && compat.supports_mid_convo_tool_changes
            && crate::transcript::get_initial_system_message(request.context.messages())
                .is_some_and(|head| !head.tools_added.is_empty());

        // Canonical replay projection (task 20.7): association is
        // validated and lossy transforms applied before the body is
        // built; association failures fail typed with zero
        // authorization/network use.
        let replay = &projection.replay;
        let request_level_tools = if native_tool_changes {
            &initial_tools
        } else {
            &current_tools
        };
        let (mut tools, _, strict_tools) = self.compile_wire_tools(
            request_level_tools,
            compat.supports_strict_tools,
            compat.supports_eager_tool_input_streaming,
            disable_preferred_strict,
        )?;
        let mut tool_projector = NativeToolChanges {
            provider: self,
            supports_strict: compat.supports_strict_tools,
            eager_input: compat.supports_eager_tool_input_streaming,
            disable_preferred_strict,
            preferred_strict_names: preferred_strict_names(&strict_tools),
            strict_tools,
        };
        let messages = serialize_messages(
            &replay.messages,
            emit_cache,
            &cache_marker,
            crate::replay::supports_images_in_catalog(&self.models, model_id),
            compat.allow_empty_signature,
            provider_thinking_level
                .as_deref()
                .map(|effort| (self.provider_id.as_str(), effort)),
            native_tool_changes.then_some(&mut tool_projector),
        )?;
        let mut body = serde_json::json!({
            "model": model_id,
            "stream": true,
            "messages": messages,
        });

        // Messages sends system instructions as text blocks, with an
        // optional cache marker on the text.
        if oauth {
            let mut blocks = vec![serde_json::json!({
                "type": "text",
                "text": "You are Claude Code, Anthropic's official CLI for Claude.",
            })];
            if !system_prompt.is_empty() {
                blocks.push(serde_json::json!({"type": "text", "text": system_prompt}));
            }
            if emit_cache {
                for block in &mut blocks {
                    block["cache_control"] = cache_marker.clone();
                }
            }
            body["system"] = serde_json::Value::Array(blocks);
        } else if !system_prompt.is_empty() {
            let mut block = serde_json::json!({"type": "text", "text": system_prompt});
            if emit_cache {
                block["cache_control"] = cache_marker.clone();
            }
            body["system"] = serde_json::json!([block]);
        }
        let max_tokens = request
            .max_tokens
            .or_else(|| model_caps.map(|model| model.capabilities.max_output_tokens))
            .ok_or_else(|| {
                ProviderError::Config(ProviderErrorSummary::attested_static(
                    "Anthropic requires max_tokens or a complete model output limit",
                ))
            })?;
        body["max_tokens"] = serde_json::Value::Number(max_tokens.into());
        if compat.supports_temperature
            && !compat.supports_mid_convo_effort
            && !native_enabled.unwrap_or(request.thinking.enabled)
            && let Some(temp) = request.temperature
        {
            body["temperature"] = serde_json::Number::from_f64(temp)
                .map(serde_json::Value::Number)
                .unwrap_or(serde_json::Value::Null);
        }
        if !request_level_tools.is_empty() {
            if emit_cache
                && compat.supports_cache_control_on_tools
                && let Some(last) = tools.last_mut()
            {
                last["cache_control"] = cache_marker.clone();
            }
            if native_tool_changes {
                // Deferred placeholder (pi DEFERRED_TOOL_PLACEHOLDER): the
                // active list never changes after this point, so the cached
                // prefix survives every tool change. Never activated.
                tools.push(serde_json::json!({
                    "name": "__pi_deferred_placeholder__",
                    "description": "Reserved placeholder. Never available. Never call this.",
                    "input_schema": {"type": "object", "properties": {}, "required": []},
                    "defer_loading": true,
                }));
            }
            body["tools"] = serde_json::Value::Array(tools);
        }
        if !request.stop_sequences.is_empty() {
            body["stop_sequences"] = serde_json::Value::Array(
                request
                    .stop_sequences
                    .iter()
                    .map(|s| serde_json::Value::String(s.clone()))
                    .collect(),
            );
        }
        if let Some(user_id) = request
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.get("user_id"))
            .and_then(serde_json::Value::as_str)
        {
            body["metadata"] = serde_json::json!({"user_id": user_id});
        }
        // Thinking assembly (task 20.39): native tri-state first, then the
        // neutral request intent. Enabled budgets follow the source
        // `|| 1024` semantics; the enabled display defaults to summarized
        // on both adaptive and numeric thinking.
        if thinking_disabled {
            // Anthropic rejects `block_binding` and effort markers under
            // disabled thinking; the typed block replaces omission.
            body["thinking"] = serde_json::json!({"type": "disabled"});
        } else if managed_effort {
            let display = native
                .and_then(|options| options.thinking_display)
                .unwrap_or(AnthropicThinkingDisplay::Summarized);
            body["thinking"] = serde_json::json!({
                "type": "adaptive", "display": display.wire_str(),
                "block_binding": {"prefix_mismatch_behavior": "drop_block"},
            });
            // Per-turn markers carry the actual effort. The fixed prelude
            // stays within organization caps and preserves the cached prefix.
            body["output_config"] = serde_json::json!({"effort": "low"});
        } else if neutral_enabled {
            let display = native
                .and_then(|options| options.thinking_display)
                .unwrap_or(AnthropicThinkingDisplay::Summarized);
            if compat.force_adaptive_thinking {
                body["thinking"] = serde_json::json!({
                    "type": "adaptive",
                    "display": display.wire_str(),
                });
                if let Some(effort) = adaptive_effort {
                    body["output_config"] = serde_json::json!({"effort": effort});
                }
            } else {
                // `|| 1024`: a missing or zero budget on enabled thinking
                // sends the source native default (pi `budget_tokens:
                // thinkingBudgetTokens || 1024`).
                let budget = native
                    .and_then(|options| options.thinking_budget_tokens)
                    .or(request.thinking.budget_tokens)
                    .filter(|budget| *budget > 0)
                    .unwrap_or(1024);
                body["thinking"] = serde_json::json!({
                    "type": "enabled",
                    "budget_tokens": budget,
                    "display": display.wire_str(),
                });
            }
        }

        // These features belong to the payload callback's Messages parameters.
        // The HTTP stage moves the final list to a header before sending.
        let mut betas: Vec<&str> = Vec::new();
        if oauth {
            betas.extend(["claude-code-20250219", OAUTH_API_BETA]);
        }
        if !current_tools.is_empty() && !compat.supports_eager_tool_input_streaming {
            betas.push("fine-grained-tool-streaming-2025-05-14");
        }
        let interleaved_enabled = if compat.supports_mid_convo_effort {
            native_enabled == Some(true)
                && model_caps.is_some_and(|model| model.capabilities.supports_thinking)
        } else {
            neutral_enabled
        };
        if interleaved_enabled
            && !compat.force_adaptive_thinking
            && native.and_then(|options| options.interleaved_thinking) != Some(false)
            && !thinking_disabled
        {
            betas.push("interleaved-thinking-2025-05-14");
        }
        if compat
            .allowed_fallback_models
            .as_ref()
            .is_some_and(|fallbacks| !fallbacks.is_empty())
        {
            betas.push("server-side-fallback-2026-07-01");
        }
        if compat.supports_mid_convo_effort {
            betas.extend([
                "mid-conversation-output-config-2026-07-01",
                "thinking-binding-controls-2026-08-01",
            ]);
        }
        if native_tool_changes {
            betas.push("inline-tools-2026-09-15");
        }
        let message_threads = threads::eligible(
            request,
            compat.supports_message_threads,
            model_caps
                .and_then(|model| model.base_url.as_deref())
                .unwrap_or(&self.default_base_url),
        );
        if message_threads {
            betas.push(threads::BETA);
        }
        if !betas.is_empty() {
            body["betas"] = serde_json::Value::Array(
                betas
                    .into_iter()
                    .map(|beta| serde_json::Value::String(beta.into()))
                    .collect(),
            );
        }

        if let Some(choice) = native.and_then(|options| options.tool_choice.as_ref()) {
            body["tool_choice"] = match choice {
                AnthropicToolChoice::Auto => serde_json::json!({"type": "auto"}),
                AnthropicToolChoice::Any => serde_json::json!({"type": "any"}),
                AnthropicToolChoice::None_ => serde_json::json!({"type": "none"}),
                AnthropicToolChoice::Named(name) => {
                    serde_json::json!({"type": "tool", "name": name})
                }
            };
        }
        if oauth {
            project_oauth_tool_names(&mut body);
        }
        if let Some(fallbacks) = compat
            .allowed_fallback_models
            .as_ref()
            .filter(|fallbacks| !fallbacks.is_empty())
        {
            body["fallbacks"] = serde_json::Value::Array(
                fallbacks
                    .iter()
                    .map(|fallback| serde_json::json!({"model": fallback.model}))
                    .collect(),
            );
        }
        let preferred_strict_names = tool_projector
            .preferred_strict_names
            .into_iter()
            .map(|name| {
                if oauth {
                    oauth_tool_name(&name).to_owned()
                } else {
                    name
                }
            })
            .collect();
        Ok(CompiledAnthropicRequest {
            body,
            message_threads,
            provider_thinking_level,
            preferred_strict_names,
            strict_tools: tool_projector.strict_tools,
        })
    }

    /// Stream events from a raw SSE response body.
    pub fn stream_from_sse(&self, sse_body: &str, cancel: CancellationToken) -> EventStream {
        let mut mapper = AnthropicMapper::new().with_deferred_terminal();
        mapper.set_model_info(None);
        let mut stream_events: Vec<Result<AssistantStreamEvent, ProviderError>> = Vec::new();
        let is_openrouter =
            self.provider_id == "openrouter" || self.default_base_url.contains("openrouter.ai");
        let mut saw_terminal_error = false;
        for (parsed, _raw) in parse_transport_events_with_raw_for_model(sse_body, is_openrouter) {
            let usage_error = matches!(
                &parsed,
                TransportParsedEvent::Public(ParsedEvent::UsageError(_))
            );
            let events = mapper.process_transport(parsed);
            saw_terminal_error = usage_error || events.iter().any(Result::is_err);
            stream_events.extend(events);
            if saw_terminal_error {
                break;
            }
        }
        if !saw_terminal_error {
            stream_events.extend(mapper.flush_pending_terminal());
        }

        let _cancel = cancel; // used by the real HTTP path
        Box::pin(stream::iter(stream_events))
    }

    /// Dispatch one attempt with its payload variant (task 20.11): the
    /// ordinary frozen payload, or the single rebuilt strict downgrade
    /// (prefer-strict removed, its own payload-callback freeze slot, one
    /// recorded downgrade diagnostic on the message).
    fn stream_dispatch(
        &self,
        mut request: Request,
        mut resolved: crate::auth::ResolvedAuth,
        attempt: crate::provider::AttemptContext,
    ) -> EventStream {
        let projection = /* frozen call */ match crate::provider::request_projection(self, &request, crate::WireApi::AnthropicMessages) {
            Ok(facts) => facts,
            Err(error) => return Box::pin(futures_util::stream::once(async move { Err(error) })),
        };
        let event_projection = projection.clone();
        crate::stream::project_call(event_projection, || -> EventStream {
            let model_id = request
                .model
                .split_once(':')
                .map(|(_, id)| id)
                .unwrap_or(&request.model);
            let selected_base = self
                .models
                .iter()
                .find(|model| model.id == model_id)
                .and_then(|model| model.base_url.as_deref())
                .unwrap_or(&self.default_base_url);
            let effective_base = crate::auth::builtin::effective_base_url(
                &self.provider_id,
                selected_base,
                &resolved,
            );
            if effective_base != selected_base {
                let mut configured = self.clone();
                if let Some(model) = configured
                    .models
                    .iter_mut()
                    .find(|model| model.id == model_id)
                {
                    model.base_url = Some(effective_base);
                } else {
                    configured.default_base_url = effective_base;
                }
                return configured.stream_dispatch(request, resolved, attempt);
            }
            request.callbacks = request.callbacks.ensure_call_scope();
            // Same as `stream` but skips per-call auth resolution: the collection
            // resolved and froze authentication once for the logical call.
            if let Err(error) = crate::provider::validate_request_capabilities(self, &request) {
                return Box::pin(stream::once(async move { Err(error) }));
            }
            let default_base_url = self.default_base_url.clone();
            let provider_id = self.provider_id.clone();
            let canonical_copilot = provider_id == "github-copilot";
            let auth_invalid_policy = self
                .auth_invalid_policy
                .for_copilot_source(&provider_id, &resolved);
            let header_owned = matches!(&resolved.provenance.source,
            crate::auth::AuthProvenanceSource::Environment { name } if name == "ANTHROPIC_AUTH_TOKEN");
            let direct_oauth_beta = !header_owned
                && !self.copilot_headers
                && self.provider_id != "cloudflare-ai-gateway"
                && ((matches!(resolved.scheme, AuthScheme::ApiKey)
                    && resolved.secret.expose_secret().contains("sk-ant-oat"))
                    || (self.direct_oauth_beta && matches!(resolved.scheme, AuthScheme::Bearer)));
            if canonical_copilot {
                project_copilot_auth(&mut resolved);
            } else if direct_oauth_beta {
                resolved.scheme = AuthScheme::Bearer;
            }
            let oauth_tool_names = if direct_oauth_beta {
                crate::transcript::get_current_tools(request.context.messages())
                    .into_iter()
                    .map(|tool| tool.name)
                    .collect()
            } else {
                Vec::new()
            };
            let model_id = request
                .model
                .split_once(':')
                .map(|(_, model_id)| model_id)
                .unwrap_or(&request.model);
            let model_info = self
                .models
                .iter()
                .find(|model| model.id == model_id)
                .cloned();
            let model_base_url = self
                .models
                .iter()
                .find(|model| model.id == model_id)
                .and_then(|model| model.base_url.clone());
            let base_url = crate::auth::builtin::effective_base_url(
                &provider_id,
                model_base_url.as_deref().unwrap_or(&default_base_url),
                &resolved,
            );
            let variant = attempt.payload_variant;
            let rebuilt_strict_variant =
                variant == crate::provider::PayloadVariant::AnthropicStrictDowngrade;
            let disable_preferred_strict = rebuilt_strict_variant
                || request
                    .callbacks
                    .disable_preferred_strict(request.session_id.as_deref());
            let CompiledAnthropicRequest {
                mut body,
                message_threads,
                provider_thinking_level,
                preferred_strict_names,
                strict_tools,
            } = match self.build_request_body_variant(
                &request,
                disable_preferred_strict,
                direct_oauth_beta,
            ) {
                Ok(compiled) => compiled,
                Err(error) => {
                    return Box::pin(stream::once(async move { Err(error) }));
                }
            };

            let cancel = request.cancel.clone();
            let timeout = request.timeout;
            let continue_thread = message_threads && !request.projection.disable_continuation;
            let copilot_headers = if self.copilot_headers {
                let native_system_messages = model_info.as_ref().is_some_and(|info| {
                    matches!(&info.compat, crate::WireCompat::AnthropicMessages(compat)
                        if compat.supports_mid_convo_system_messages)
                });
                github_copilot_route_headers(
                    &request,
                    self.headers.configured(),
                    &[],
                    model_info
                        .as_ref()
                        .map_or(&[], |model| model.headers.as_slice()),
                    native_system_messages,
                )
            } else {
                Ok(Vec::new())
            };
            let extra_headers = copilot_headers.map(|mut route_headers| {
                if direct_oauth_beta || canonical_copilot {
                    route_headers.extend([
                        ("accept".into(), "application/json".into()),
                        (
                            "anthropic-dangerous-direct-browser-access".into(),
                            "true".into(),
                        ),
                    ]);
                }
                if direct_oauth_beta {
                    route_headers.extend([
                        ("user-agent".into(), CLAUDE_CODE_USER_AGENT.into()),
                        ("x-app".into(), "cli".into()),
                    ]);
                }
                if !direct_oauth_beta && !self.copilot_headers {
                    let selected = self.models.iter().find(|model| model.id == model_id);
                    let compat = selected.and_then(|model| match &model.compat {
                        WireCompat::AnthropicMessages(compat) => Some(compat),
                        _ => None,
                    });
                    let openrouter = provider_id == "openrouter"
                        || selected
                            .and_then(|model| model.base_url.as_deref())
                            .unwrap_or(&default_base_url)
                            .contains("openrouter.ai");
                    let enabled = compat
                        .and_then(|compat| compat.send_session_affinity_headers)
                        .unwrap_or(openrouter);
                    if enabled
                        && request.cache_retention != CacheRetention::Disabled
                        && let Some(session) =
                            request.session_id.as_deref().filter(|id| !id.is_empty())
                    {
                        use crate::model_info::AnthropicSessionAffinityFormat;
                        let format = compat
                            .and_then(|compat| compat.session_affinity_format)
                            .or_else(|| {
                                openrouter.then_some(AnthropicSessionAffinityFormat::OpenRouter)
                            });
                        let name = match format {
                            Some(AnthropicSessionAffinityFormat::OpenRouter) => "x-session-id",
                            None => "x-session-affinity",
                        };
                        route_headers.push((name.into(), session.to_owned()));
                    }
                }
                self.headers.prepare_chat_headers(
                    model_info.as_ref(),
                    (&provider_id, &base_url),
                    &route_headers,
                    &request,
                    OptionsOverlay::Exact {
                        anthropic_beta: true,
                    },
                    self.copilot_headers
                        .then_some(is_github_copilot_managed_header),
                )
            });
            let callbacks = request.callbacks.clone();
            let http_client = self.client.clone();
            let beta_messages_query = self.beta_messages_query || canonical_copilot;
            let federation = self.federation.clone();
            // Keep the downgrade on the rebuilt variant's partial even when
            // it fails or is cancelled before the first stream event.
            let diagnostics_seed = if rebuilt_strict_variant {
                vec![crate::stream::AssistantDiagnostic {
                    kind: "anthropic_strict_tools_fallback".into(),
                    reason: "strict_tool_limits_exceeded".into(),
                    detail: None,
                }]
            } else {
                Vec::new()
            };

            let snapshot = crate::stream::ProducerSnapshot::with_projection(projection);
            if provider_thinking_level.is_some() || !diagnostics_seed.is_empty() {
                let mut partial = empty_assistant_message(&provider_id);
                partial.model = model_id.to_owned();
                partial.provider_thinking_level = provider_thinking_level.clone();
                partial.diagnostics.clone_from(&diagnostics_seed);
                if rebuilt_strict_variant {
                    partial.response_model = Some(String::new());
                }
                snapshot.record(&partial);
            }
            let producer_snapshot = snapshot.clone();
            let (tx, rx) = tokio::sync::mpsc::channel(64);
            let tx_closed = tx.clone();
            let producer_cancel = cancel.clone();
            let stream_cancel = cancel.clone();
            let session_id = request.session_id;
            // Explicit frozen telemetry context (task 20.54/AIR-055): the producer
            // task runs under the captured parent/Dispatch when provided;
            // omission observes nothing.
            let telemetry = request.telemetry_context.clone();

            let producer = async move {
                let work = async {
                    let headers = async {
                        extra_headers?
                            .resolve(&callbacks)
                            .await?
                            .transform_assembled(&callbacks, &[])
                            .await
                    }
                    .await;
                    let mut extra_headers = match headers {
                        Ok(headers) => headers,
                        Err(error) => {
                            let _ = send_or_cancel(&producer_cancel, &tx, Err(error)).await;
                            return;
                        }
                    };
                    let beta = std::mem::take(&mut extra_headers.anthropic_beta);
                    apply_configured_beta(
                        &mut body,
                        beta.configured.as_ref().map(Option::as_deref),
                    );
                    let body = match callbacks.apply_payload_async(variant.label(), body).await {
                        Ok(body) => body,
                        Err(error) => {
                            let _ = send_or_cancel(&producer_cancel, &tx, Err(error)).await;
                            return;
                        }
                    };
                    let request_tools = body
                        .get("tools")
                        .and_then(serde_json::Value::as_array)
                        .into_iter()
                        .flatten();
                    let inline_tools = body
                        .get("messages")
                        .and_then(serde_json::Value::as_array)
                        .into_iter()
                        .flatten()
                        .flat_map(|message| {
                            message
                                .get("content")
                                .and_then(serde_json::Value::as_array)
                                .into_iter()
                                .flatten()
                        })
                        .filter(|block| block["type"] == "tool_addition")
                        .filter_map(|block| {
                            block.get("tool").and_then(|tool| tool.get("definition"))
                        });
                    let has_preferred_strict = !preferred_strict_names.is_empty()
                        && request_tools.chain(inline_tools).any(|tool| {
                            tool.get("strict").and_then(serde_json::Value::as_bool) == Some(true)
                                && tool
                                    .get("name")
                                    .and_then(serde_json::Value::as_str)
                                    .is_some_and(|name| {
                                        preferred_strict_names
                                            .iter()
                                            .any(|preferred| preferred == name)
                                    })
                        });
                    if let Err(e) = Self::stream_http(
                        http_client,
                        resolved,
                        base_url,
                        provider_id,
                        auth_invalid_policy,
                        has_preferred_strict,
                        session_id.as_deref(),
                        continue_thread,
                        attempt,
                        strict_tools,
                        oauth_tool_names,
                        diagnostics_seed,
                        provider_thinking_level,
                        model_info,
                        direct_oauth_beta,
                        beta_messages_query,
                        body,
                        beta.fallback,
                        cancel,
                        timeout,
                        extra_headers,
                        callbacks,
                        producer_snapshot,
                        federation,
                        &tx,
                    )
                    .await
                    {
                        let _ = tx.send(Err(e)).await;
                    }
                };

                tokio::select! {
                    biased;
                    _ = producer_cancel.cancelled() => (),
                    _ = tx_closed.closed() => (),
                    _ = work => {},
                }
            };
            if let Some(context) = telemetry {
                tokio::spawn(context.instrument(producer));
            } else {
                tokio::spawn(producer);
            }

            Box::pin(
                CancelAwareReceiverStream::with_snapshot(rx, stream_cancel, snapshot)
                    .with_cancellation_tail(crate::stream::CancellationTail::InFlightFrame),
            )
        })
    }

    /// Real HTTP streaming: POST to Anthropic Messages API and parse SSE from the byte stream.
    #[allow(clippy::too_many_arguments)]
    async fn stream_http(
        client: Arc<crate::http::HttpClient>,
        mut resolved: ResolvedAuth,
        base_url: String,
        provider_id: String,
        auth_invalid_policy: AuthInvalidPolicy,
        has_preferred_strict: bool,
        session_id: Option<&str>,
        continue_thread: bool,
        attempt: crate::provider::AttemptContext,
        strict_tools: Vec<crate::message::ToolDef>,
        oauth_tool_names: Vec<String>,
        mut diagnostics_seed: Vec<crate::stream::AssistantDiagnostic>,
        provider_thinking_level: Option<String>,
        model_info: Option<ModelInfo>,
        direct_oauth_beta: bool,
        beta_messages_query: bool,
        mut body: serde_json::Value,
        beta_fallback: Option<http::HeaderValue>,
        cancel: CancellationToken,
        timeout: Option<std::time::Duration>,
        extra_headers: ChatHeaders,
        callbacks: crate::callbacks::RequestCallbacks,
        snapshot: crate::stream::ProducerSnapshot,
        federation: FederationCache,
        tx: &tokio::sync::mpsc::Sender<Result<AssistantStreamEvent, ProviderError>>,
    ) -> Result<(), ProviderError> {
        let federated = matches!(resolved.scheme, AuthScheme::AnthropicFederation);
        let output_config = project_legacy_output_config(&body);
        let beta = project_beta_header(&mut body, beta_fallback, federated);
        let selectors = project_messages_selectors(&mut body);
        let rebuilt =
            attempt.payload_variant == crate::provider::PayloadVariant::AnthropicStrictDowngrade;
        let thread = session_id.filter(|_| continue_thread).and_then(|session| {
            let beta = beta.as_ref().ok()?;
            let plans = callbacks.anthropic_thread_plans();
            if rebuilt && let Some(diagnostic) = plans.ordinary_diagnostic() {
                diagnostics_seed.insert(0, diagnostic);
            }
            threads::ThreadAttempt::new(
                plans,
                rebuilt,
                session,
                &provider_id,
                &base_url,
                &body,
                beta.as_ref(),
            )
        });
        // Pi claims the matching reply before Messages validates output options.
        // The fingerprint uses the callback's original output_config.
        let output_config = output_config?;
        let beta = beta?;
        let mut payload_headers = selectors?;
        if let Some(beta) = beta {
            payload_headers.insert("anthropic-beta", beta);
        }
        let federation = if federated {
            if provider_id != "anthropic" {
                return Err(ProviderError::Config(
                    ProviderErrorSummary::attested_static(
                        "Federation is only supported by the anthropic provider",
                    ),
                ));
            }
            let entry = federation.bind(&base_url, &resolved, &client)?;
            resolved.secret = entry.token().await?;
            Some(entry)
        } else {
            None
        };
        let client = federation
            .as_ref()
            .map_or_else(|| client.client(), |entry| entry.messages_client());
        if let Some(diagnostic) = thread.as_ref().and_then(threads::ThreadAttempt::diagnostic) {
            diagnostics_seed.push(diagnostic);
        }
        let mut has_pre_send_diagnostics = !diagnostics_seed.is_empty();
        let allow_empty_signature = model_info.as_ref().is_some_and(|model| {
            matches!(&model.compat, WireCompat::AnthropicMessages(compat) if compat.allow_empty_signature)
        });
        let mut mapper = AnthropicMapper::new_for_provider(&provider_id).with_deferred_terminal();
        mapper.set_model_info(model_info);
        mapper.set_strict_tools(strict_tools);
        mapper.oauth_tool_names = oauth_tool_names;
        mapper.seed_diagnostics(diagnostics_seed);
        mapper.partial.provider_thinking_level = provider_thinking_level;
        // Keep the requested route for continuation even when the service
        // reports a resolved model name for an alias.
        mapper.partial.model = body["model"].as_str().unwrap_or_default().to_owned();
        // An explicitly unknown report must not fall back to the requested
        // alias when the Agent derives actual-route evidence.
        mapper.partial.response_model = Some(String::new());

        let secret = resolved.secret.expose_secret();
        let url = format!("{}/v1/messages", base_url.trim_end_matches('/'));
        let mut template = client
            .post(url)
            .header("anthropic-version", "2023-06-01")
            .header("content-type", "application/json");
        if beta_messages_query || callbacks.uses_opencode_factory() {
            template = template.query(&[("beta", "true")]);
        }
        // The SDK applies resource-specific fields after client defaults.
        template = extra_headers.apply(template)?.headers(payload_headers);
        if let Some(d) = timeout {
            template = template.timeout(d);
        }
        let template = match resolved.scheme {
            AuthScheme::ApiKey if provider_id == "cloudflare-ai-gateway" => {
                template.header("cf-aig-authorization", format!("Bearer {secret}"))
            }
            AuthScheme::ApiKey => template.header("x-api-key", secret),
            AuthScheme::Bearer | AuthScheme::AnthropicFederation => {
                template.header("authorization", format!("Bearer {secret}"))
            }
            AuthScheme::AwsSigV4(_) => {
                return Err(ProviderError::Config(
                    ProviderErrorSummary::attested_static(
                        "Anthropic cannot dispatch the selected authentication scheme",
                    ),
                ));
            }
        };
        let template = template.build().map_err(http_request_error)?;
        let response = loop {
            if cancel.is_cancelled() {
                return Err(snapshot.failure(ProviderError::Cancelled));
            }
            let mut wire_body = thread
                .as_ref()
                .map_or_else(|| Cow::Borrowed(&body), |thread| thread.body(&body));
            if let Some(config) = &output_config {
                let params = wire_body.to_mut().as_object_mut().expect("Messages object");
                params.shift_remove("output_format");
                params.insert("output_config".into(), config.clone());
            }
            let mut request = template.try_clone().expect("request template has no body");
            *request.body_mut() = Some(
                serde_json::to_string(wire_body.as_ref())
                    .unwrap_or_default()
                    .into(),
            );
            if has_pre_send_diagnostics {
                snapshot.record(&mapper.partial);
            }
            let response = client.execute(request).await.map_err(|error| {
                let error = http_request_error(error);
                if has_pre_send_diagnostics {
                    snapshot.failure(error)
                } else {
                    error
                }
            })?;
            let status = response.status();
            if status.is_success() {
                break response;
            }
            if status.as_u16() == 401
                && let Some(federation) = &federation
            {
                federation.invalidate();
            }

            let headers = response.headers().clone();
            let retry = crate::retry::HttpRetryAdvice::for_chat(status.as_u16(), Some(&headers));
            let inspect_strict = status.as_u16() == 400 && has_preferred_strict;
            let can_resend = !matches!(status.as_u16(), 401 | 403)
                && (!retry.retryable() || attempt.attempt >= attempt.max_attempts)
                && thread
                    .as_ref()
                    .is_some_and(threads::ThreadAttempt::can_resend);
            let bytes = crate::http::observe_chat_rejection(
                response,
                &callbacks,
                &cancel,
                timeout,
                true,
                inspect_strict || can_resend,
            )
            .await
            .map_err(|error| {
                if has_pre_send_diagnostics {
                    snapshot.failure(error)
                } else {
                    error
                }
            })?;
            if cancel.is_cancelled() {
                return Err(snapshot.failure(ProviderError::Cancelled));
            }
            let rejection = bytes
                .as_deref()
                .filter(|_| inspect_strict || can_resend)
                .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(bytes).ok());
            let error = rejection.as_ref().and_then(|body| body.get("error"));
            // The resend changes the request shape once. A transport retry
            // uses that same shape and the acquisition owner's remaining budget.
            if can_resend
                && let (Some(thread), Some(error)) = (&thread, error)
                && thread.resend(status.as_u16(), error)
            {
                mapper.partial.diagnostics.extend(thread.diagnostic());
                has_pre_send_diagnostics = true;
                continue;
            }
            // Keep strict-tool downgrade separate from thread rejection.
            if inspect_strict
                && let Some(error) = error
                && error["type"] == "invalid_request_error"
                && let Some(message) = error["message"].as_str()
                && strict_tool_limits::is_limit_message(message)
            {
                strict_tool_limits::mark_exceeded(session_id);
                return Err(ProviderError::StrictToolLimits {
                    detail: ProviderErrorSummary::sanitized(message),
                });
            }
            return Err(snapshot
                .failure(map_http_status(
                    status,
                    &headers,
                    auth_invalid_policy,
                    &provider_id,
                ))
                .with_assistant_error_detail(crate::http::context_rejection_detail(
                    status,
                    bytes.as_deref(),
                    false,
                ))
                .with_http_retry(retry));
        };
        if let Some(thread) = &thread {
            thread.received_headers();
        }
        let status = response.status();
        // Successful headers hand off response ownership before callbacks
        // or body processing. A later error cannot authorize another send.
        snapshot.received_response();
        mapper.set_snapshot(snapshot.clone());
        crate::http::notify_response(&callbacks, status, response.headers())
            .await
            .map_err(|error| mapper.failure(error))?;
        if let Some(start) = mapper.take_start()
            && !send_or_cancel(&cancel, tx, Ok(start)).await?
        {
            return Ok(());
        }
        let mut byte_stream = response.bytes_stream();
        let mut buffer = Vec::new();
        let is_openrouter = provider_id == "openrouter" || base_url.contains("openrouter.ai");
        let result: Result<(), ProviderError> = async {
            loop {
                let chunk = tokio::select! {
                    _ = cancel.cancelled() => {
                        return Err(mapper.failure(ProviderError::Cancelled));
                    }
                    chunk = byte_stream.next() => {
                        chunk
                    }
                };

                let eof = chunk.is_none();
                if let Some(chunk) = chunk {
                    let chunk = chunk.map_err(|e| {
                        if e.is_timeout() {
                            ProviderError::Timeout
                        } else if e.is_connect() {
                            ProviderError::Network(ProviderErrorSummary::sanitized(e.to_string()))
                        } else {
                            ProviderError::StreamError(ProviderErrorSummary::sanitized(
                                e.to_string(),
                            ))
                        }
                    })?;
                    buffer.extend_from_slice(&chunk);
                }

                for (parsed, raw) in drain_sse_events(&mut buffer, eof, is_openrouter)? {
                    if cancel.is_cancelled() {
                        return Ok(());
                    }
                    // A typed transport error (for example a mid-output
                    // fallback) terminates the source immediately. A
                    // successful message_stop is only pending, so its tail
                    // frames still reach the raw observer below.
                    if mapper.saw_done && !mapper.has_pending_terminal() {
                        return Ok(());
                    }
                    // Raw observer first: strictly before normalization, in
                    // wire order; its failure ends the call with the partial
                    // preserved (task 20.51).
                    if let Some(raw) = raw.as_ref()
                        && !matches!(
                            parsed,
                            TransportParsedEvent::Public(ParsedEvent::Valid(
                                AnthropicEvent::Error { .. }
                            ))
                        )
                        && let Err(error) = callbacks.notify_raw_async(raw).await
                    {
                        return Err(mapper.failure(error));
                    }
                    match parsed {
                        TransportParsedEvent::Public(ParsedEvent::UsageError(error)) => {
                            return Err(mapper.failure(error));
                        }
                        parsed => {
                            let items = mapper.process_transport(parsed);
                            if cancel.is_cancelled() {
                                snapshot.retain_cancelled_frame(items);
                                return Ok(());
                            }
                            for item in items {
                                if !send_or_cancel(&cancel, tx, item).await? {
                                    return Ok(()); // receiver dropped
                                }
                            }
                        }
                    }
                }
                if eof {
                    break;
                }
            }

            if mapper.has_pending_terminal() {
                if let Some(thread) = &thread
                    && thread.is_threaded()
                    && !cancel.is_cancelled()
                {
                    record_thread_reply(
                        thread,
                        &mapper.partial,
                        direct_oauth_beta,
                        allow_empty_signature,
                    );
                }
                for item in mapper.flush_pending_terminal() {
                    if !send_or_cancel(&cancel, tx, item).await? {
                        return Ok(());
                    }
                }
            } else if !mapper.saw_done {
                // Stream ended without a terminal event  - surface as provider protocol error
                let err = ProviderError::StreamError(ProviderErrorSummary::attested_static(
                    "stream ended without a terminal event (message_stop or error)",
                ));
                let _ = send_or_cancel(&cancel, tx, Err(mapper.failure(err))).await;
            }

            Ok(())
        }
        .await;
        result.map_err(|cause| mapper.failure(cause))
    }
}

fn http_request_error(error: reqwest::Error) -> ProviderError {
    if error.is_timeout() {
        ProviderError::Timeout
    } else {
        ProviderError::Network(ProviderErrorSummary::sanitized(error.to_string()))
    }
}

fn record_thread_reply(
    thread: &threads::ThreadAttempt<'_>,
    message: &AssistantMessage,
    oauth: bool,
    allow_empty_signature: bool,
) {
    if !matches!(
        message.stop_reason,
        StopReason::Stop | StopReason::Length | StopReason::ToolUse
    ) || message.response_model.as_deref() != Some(message.model.as_str())
    {
        return;
    }
    let Some(id) = &message.response_id else {
        return;
    };
    let Ok(reply) = serialize_messages(
        &[crate::message::Message::Assistant(message.clone())],
        false,
        &serde_json::Value::Null,
        false,
        allow_empty_signature,
        None,
        None,
    ) else {
        return;
    };
    // Convert the reply exactly as the next full request will, including
    // OAuth tool names, without manufacturing a tool-result placeholder.
    let mut payload = serde_json::json!({"messages": reply});
    if oauth {
        project_oauth_tool_names(&mut payload);
    }
    if let Some(reply) = payload["messages"].as_array() {
        thread.record_reply(id, reply);
    }
}

// ---------------------------------------------------------------------------
// Streaming helpers
// ---------------------------------------------------------------------------

/// Wrapper to adapt `tokio::sync::mpsc::Receiver` to `futures_core::Stream`.
/// Drain complete SSE events from a growing buffer.
/// Leaves incomplete data in the buffer and keeps private transport markers
/// separate from public content events.
/// Decode only complete frames so UTF-8 and CRLF split across HTTP chunks
/// remain unchanged, including the text covered by a thinking signature.
fn drain_sse_events(
    buffer: &mut Vec<u8>,
    eof: bool,
    is_openrouter: bool,
) -> Result<Vec<(TransportParsedEvent, Option<serde_json::Value>)>, ProviderError> {
    let mut events = Vec::new();
    loop {
        let mut line_start = 0;
        let mut offset = 0;
        let end = loop {
            let Some(byte) = buffer.get(offset) else {
                break None;
            };
            let width = match byte {
                b'\n' => 1,
                b'\r' => {
                    // A trailing CR may be the first half of CRLF. At EOF it
                    // is a complete lone-CR line ending.
                    if offset + 1 == buffer.len() && !eof {
                        break None;
                    }
                    if buffer.get(offset + 1) == Some(&b'\n') {
                        2
                    } else {
                        1
                    }
                }
                _ => {
                    offset += 1;
                    continue;
                }
            };
            let empty_line = offset == line_start;
            offset += width;
            if empty_line {
                break Some(offset);
            }
            line_start = offset;
        };
        let Some(end) = end else {
            break;
        };
        // Frames end on ASCII line terminators, so decoding complete frames
        // with the streaming replacement decoder preserves multi-byte
        // characters and replaces each maximal invalid subsequence with one
        // U+FFFD instead of failing the call (AIR-006).
        let frame_bytes: Vec<u8> = buffer.drain(..end).collect();
        let mut frame_decoder = crate::api::shared::text_decode::StreamTextDecoder::new();
        let mut chunk = frame_decoder.push(&frame_bytes);
        chunk.push_str(&frame_decoder.finish());
        let normalized = chunk.replace("\r\n", "\n").replace('\r', "\n");
        events.extend(parse_transport_events_with_raw_for_model(
            &normalized,
            is_openrouter,
        ));
    }
    Ok(events)
}

fn apply_configured_beta(body: &mut serde_json::Value, configured: Option<Option<&str>>) {
    let Some(configured) = configured else {
        return;
    };
    let mut features = Vec::new();
    for feature in configured
        .unwrap_or_default()
        .split(',')
        .map(crate::schema::ecma_number::js_trim)
    {
        if !feature.is_empty() && !features.contains(&feature) {
            features.push(feature);
        }
    }
    if features.is_empty() {
        if let Some(params) = body.as_object_mut() {
            params.shift_remove("betas");
        }
    } else {
        body["betas"] = serde_json::json!(features);
    }
}

/// Move Messages selectors out of the payload before any federation exchange.
/// Missing and null selectors leave the client defaults in place.
fn project_messages_selectors(
    body: &mut serde_json::Value,
) -> Result<http::HeaderMap, ProviderError> {
    let mut headers = http::HeaderMap::new();
    if let Some(params) = body.as_object_mut() {
        for (field, name) in [
            ("user_profile_id", "anthropic-user-profile-id"),
            ("workspace_id", "anthropic-workspace-id"),
        ] {
            let Some(value) = params.shift_remove(field).filter(|value| !value.is_null()) else {
                continue;
            };
            let Some(mut value) = value.as_str().and_then(fetch_header_value) else {
                return Err(ProviderError::RequestFailed(
                    ProviderErrorSummary::sanitized(format!("invalid Messages {name} header")),
                ));
            };
            value.set_sensitive(true);
            headers.insert(name, value);
        }
    }
    Ok(headers)
}

/// Return the SDK's wire-only replacement for the deprecated field.
fn project_legacy_output_config(
    body: &serde_json::Value,
) -> Result<Option<serde_json::Value>, ProviderError> {
    let truthy = |value: &serde_json::Value| match value {
        serde_json::Value::Null => false,
        serde_json::Value::Bool(value) => *value,
        serde_json::Value::Number(value) => value.as_f64().is_some_and(|value| value != 0.0),
        serde_json::Value::String(value) => !value.is_empty(),
        serde_json::Value::Array(_) | serde_json::Value::Object(_) => true,
    };
    let Some(format) = body.get("output_format").filter(|value| truthy(value)) else {
        return Ok(None);
    };
    if body.pointer("/output_config/format").is_some_and(truthy) {
        return Err(ProviderError::RequestFailed(
            ProviderErrorSummary::attested_static(
                "Both output_format and output_config.format were provided. Please use only output_config.format (output_format is deprecated).",
            ),
        ));
    }
    let mut config = body["output_config"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    config.insert("format".into(), format.clone());
    Ok(Some(serde_json::Value::Object(config)))
}

/// A configured default survives when the payload supplies no beta list.
fn project_beta_header(
    body: &mut serde_json::Value,
    fallback: Option<http::HeaderValue>,
    federated: bool,
) -> Result<Option<http::HeaderValue>, ProviderError> {
    let betas = body
        .as_object_mut()
        .and_then(|params| params.shift_remove("betas"));
    let betas: Option<Vec<String>> = match betas {
        None | Some(serde_json::Value::Null) => None,
        Some(value) => Some(serde_json::from_value(value).map_err(|_| {
            ProviderError::CallbackPhase(ProviderErrorSummary::attested_static(
                "Messages betas must be a list of strings",
            ))
        })?),
    };
    let invalid = || {
        ProviderError::RequestFailed(ProviderErrorSummary::attested_static(
            "invalid Messages anthropic-beta header",
        ))
    };
    let header = match betas {
        Some(betas) => Some(fetch_header_value(&betas.join(",")).ok_or_else(invalid)?),
        None => fallback,
    };
    if !federated {
        return Ok(header);
    }
    let Some(header) = header else {
        return Ok(Some(http::HeaderValue::from_static(OAUTH_API_BETA)));
    };
    // Fetch carries ByteString values, including non-ASCII Latin-1.
    let value: String = header.as_bytes().iter().copied().map(char::from).collect();
    let mut features: Vec<_> = value
        .split(',')
        .map(crate::schema::ecma_number::js_trim)
        .collect();
    if features.contains(&OAUTH_API_BETA) {
        return Ok(Some(header));
    }
    features.push(OAUTH_API_BETA);
    Ok(Some(
        fetch_header_value(&features.join(",")).ok_or_else(invalid)?,
    ))
}

/// Map an HTTP status code and headers to a `ProviderError`.
///
/// `policy` is route construction policy rather than HTTP auth syntax. Both
/// auth-invalid outcomes drop the response body because a proxy may echo the
/// submitted credential.
fn map_http_status(
    status: reqwest::StatusCode,
    headers: &reqwest::header::HeaderMap,
    policy: AuthInvalidPolicy,
    provider_id: &str,
) -> ProviderError {
    match status.as_u16() {
        401 | 403 => policy.error(provider_id),
        429 => ProviderError::RateLimited {
            retry_after_ms: crate::retry::parse_retry_after(headers),
        },
        408 | 504 => ProviderError::Timeout,
        code => ProviderError::ProviderSide(ProviderErrorSummary::from_http_response(code)),
    }
}

fn serialize_messages(
    messages: &[crate::message::Message],
    emit_cache: bool,
    cache_marker: &serde_json::Value,
    supports_images: bool,
    allow_empty_signature: bool,
    managed_effort: Option<(&str, &str)>,
    mut tool_changes: Option<&mut NativeToolChanges<'_>>,
) -> Result<serde_json::Value, crate::provider::ProviderError> {
    use crate::message::{AssistantContent, ImageSource, OutputContent};

    fn image_block(
        source: &ImageSource,
        media_type: &crate::message::MediaType,
    ) -> serde_json::Value {
        match source {
            ImageSource::Url { url } => serde_json::json!({
                "type": "image",
                "source": {"type": "url", "url": url},
            }),
            ImageSource::Base64 { data } => serde_json::json!({
                "type": "image",
                "source": {
                    "type": "base64",
                    "media_type": media_type.as_str(),
                    "data": data,
                },
            }),
            ImageSource::Bytes { data } => serde_json::json!({
                "type": "image",
                "source": {
                    "type": "base64",
                    "media_type": media_type.as_str(),
                    "data": base64::Engine::encode(
                        &base64::engine::general_purpose::STANDARD,
                        data,
                    ),
                },
            }),
        }
    }

    let mut array: Vec<serde_json::Value> = Vec::new();
    // Native tool changes (task 20.39, pi `nativeToolChanges`): later
    // system messages stay native and carry by-value `tool_addition`
    // blocks (same-name redefinitions included) plus `tool_removal`
    // references. They are held back until the next assistant message (or
    // the end) so a `tool_result` still immediately follows its `tool_use`.
    let mut pending_system: Vec<serde_json::Value> = Vec::new();
    let flush_pending_system =
        |array: &mut Vec<serde_json::Value>, pending: &mut Vec<serde_json::Value>| {
            array.append(pending);
        };
    // Error-result images split out of their tool_result blocks, flushed
    // after the turn's tool results (pinned splitErrorToolResultImages,
    // #10794): each entry is a caption plus the deferred image blocks, and
    // the source text is preserved with a placeholder in place of each
    // image run.
    let mut turn_tool_results: Vec<serde_json::Value> = Vec::new();
    let mut turn_error_images: Vec<(String, Vec<serde_json::Value>)> = Vec::new();

    fn flush_tool_turn(
        array: &mut Vec<serde_json::Value>,
        turn_tool_results: &mut Vec<serde_json::Value>,
        turn_error_images: &mut Vec<(String, Vec<serde_json::Value>)>,
    ) {
        if turn_tool_results.is_empty() && turn_error_images.is_empty() {
            return;
        }
        let mut content = std::mem::take(turn_tool_results);
        for (caption, images) in turn_error_images.drain(..) {
            content.push(serde_json::json!({"type": "text", "text": caption}));
            content.extend(images);
        }
        array.push(serde_json::json!({"role": "user", "content": content}));
    }

    for msg in messages {
        match msg {
            crate::message::Message::User(u) => {
                flush_tool_turn(&mut array, &mut turn_tool_results, &mut turn_error_images);
                let content: Vec<serde_json::Value> = u
                    .content
                    .iter()
                    .map(|c| match c {
                        crate::message::InputContent::Text { text } => {
                            serde_json::json!({"type": "text", "text": text})
                        }
                        crate::message::InputContent::Image { source, media_type } => {
                            image_block(source, media_type)
                        }
                    })
                    .collect();
                array.push(serde_json::json!({"role": "user", "content": content}));
            }
            crate::message::Message::Assistant(a) => {
                flush_tool_turn(&mut array, &mut turn_tool_results, &mut turn_error_images);
                // The replay projection already applied the continuation
                // identity rules (AIR-010/RP-02): every thinking block in
                // this list is same-identity, and malformed proposals on
                // this object wire were replaced by explicit failure
                // contexts. Unsigned thinking follows the selected model's
                // wire policy without changing canonical replay or its facts.
                let content: Vec<serde_json::Value> = a
                    .content
                    .iter()
                    .filter_map(|c| Some(match c {
                        AssistantContent::Text { text, .. } => {
                            serde_json::json!({"type": "text", "text": text})
                        }
                        AssistantContent::ToolCall { tool_call } => {
                            serde_json::json!({
                                "type": "tool_use",
                                "id": tool_call.id,
                                "name": tool_call.name,
                                "input": serde_json::from_str::<serde_json::Value>(
                                    &tool_call.arguments
                                ).unwrap_or_else(|_| serde_json::json!({})),
                            })
                        }
                        AssistantContent::Thinking {
                            thinking,
                            signature,
                        } => {
                            let signature = signature.as_deref().filter(|value| {
                                !crate::schema::ecma_number::js_trim(value).is_empty()
                            });
                            if let Some(signature) = signature {
                                serde_json::json!({
                                    "type": "thinking", "thinking": thinking, "signature": signature
                                })
                            } else if crate::schema::ecma_number::js_trim(thinking).is_empty() {
                                return None;
                            } else if allow_empty_signature {
                                serde_json::json!({
                                    "type": "thinking", "thinking": thinking, "signature": ""
                                })
                            } else {
                                serde_json::json!({"type": "text", "text": thinking})
                            }
                        }
                        AssistantContent::RedactedThinking { data } => {
                            serde_json::json!({"type": "redacted_thinking", "data": data})
                        }
                    }))
                    .collect();
                if !content.is_empty() {
                    flush_pending_system(&mut array, &mut pending_system);
                    if let Some((provider, _)) = managed_effort
                        && a.provider == provider
                        && a.wire == Some(crate::WireApi::AnthropicMessages)
                        && let Some(effort @ ("low" | "medium" | "high" | "xhigh" | "max")) =
                            a.provider_thinking_level.as_deref()
                    {
                        array.push(serde_json::json!({
                            "role": "system", "content": [], "output_config": {"effort": effort},
                        }));
                    }
                    array.push(serde_json::json!({"role": "assistant", "content": content}));
                }
            }
            crate::message::Message::System(system) => {
                let mut blocks = Vec::new();
                let text = crate::transcript::render_system_message_update(system);
                if !text.is_empty() {
                    blocks.push(serde_json::json!({"type": "text", "text": text}));
                }
                if let Some(projector) = tool_changes.as_mut() {
                    blocks.extend(projector.system_blocks(system)?);
                }
                if !blocks.is_empty() {
                    pending_system.push(serde_json::json!({"role": "system", "content": blocks}));
                }
            }
            crate::message::Message::ToolResult(t) => {
                // Results keep their tool association, ordering and explicit
                // failure flag. Real image blocks ride the content array on
                // image-capable routes (AIR-014/V-08). Error results cannot
                // carry images on this wire: they are split out and sent
                // after the turn's tool results in the same user message
                // (pinned splitErrorToolResultImages, #10794).
                let has_images = t
                    .content
                    .iter()
                    .any(|c| matches!(c, OutputContent::Image { .. }));
                if supports_images
                    && let Some(split) = crate::replay::split_error_tool_result_images(t)
                {
                    turn_tool_results.push(serde_json::json!({
                        "type": "tool_result",
                        "tool_use_id": t.tool_call_id,
                        "content": split.content.join("\n"),
                        "is_error": true,
                    }));
                    turn_error_images.push((
                        split.caption,
                        split
                            .images
                            .into_iter()
                            .map(|(source, media_type)| image_block(source, &media_type))
                            .collect(),
                    ));
                    continue;
                }
                if !supports_images || !has_images {
                    turn_tool_results.push(serde_json::json!({
                        "type": "tool_result",
                        "tool_use_id": t.tool_call_id,
                        "content": crate::message::output_content_text(&t.content),
                        "is_error": t.is_error,
                    }));
                    continue;
                }
                let blocks: Vec<serde_json::Value> = t
                    .content
                    .iter()
                    .map(|c| match c {
                        OutputContent::Text { text } => {
                            serde_json::json!({"type": "text", "text": text})
                        }
                        OutputContent::Image { source, media_type } => {
                            image_block(source, media_type)
                        }
                    })
                    .collect();
                turn_tool_results.push(serde_json::json!({
                    "type": "tool_result",
                    "tool_use_id": t.tool_call_id,
                    "content": blocks,
                    "is_error": t.is_error,
                }));
            }
        }
    }
    flush_tool_turn(&mut array, &mut turn_tool_results, &mut turn_error_images);
    flush_pending_system(&mut array, &mut pending_system);

    array.retain(|message| {
        message["role"] != "assistant"
            || message["content"]
                .as_array()
                .is_none_or(|content| !content.is_empty())
    });

    // Move the conversation breakpoint with the latest input. A trailing
    // assistant reply and an empty or ineligible final block leave it absent.
    if emit_cache
        && let Some(last) = array.last_mut()
        && matches!(last["role"].as_str(), Some("user" | "system"))
        && let Some(block) = last["content"]
            .as_array_mut()
            .and_then(|blocks| blocks.last_mut())
        && matches!(
            block["type"].as_str(),
            Some("text" | "image" | "tool_result" | "tool_addition" | "tool_removal")
        )
    {
        block["cache_control"] = cache_marker.clone();
    }

    if let Some((_, effort)) = managed_effort {
        array.push(serde_json::json!({
            "role": "system", "content": [], "output_config": {"effort": effort},
        }));
    }

    Ok(serde_json::Value::Array(array))
}

/// Native tool-change projection for one mid-conversation system message
/// (task 20.39): by-value `tool_addition` definitions (same-name
/// redefinitions are additions, never removals) and `tool_removal`
/// references, after the message's text block.
struct NativeToolChanges<'a> {
    provider: &'a AnthropicMessagesWireAdapter,
    supports_strict: bool,
    eager_input: bool,
    disable_preferred_strict: bool,
    preferred_strict_names: Vec<String>,
    strict_tools: Vec<crate::message::ToolDef>,
}

impl NativeToolChanges<'_> {
    fn system_blocks(
        &mut self,
        system: &crate::transcript::SystemMessage,
    ) -> Result<Vec<serde_json::Value>, crate::provider::ProviderError> {
        let mut blocks = Vec::new();
        let redefined: std::collections::HashSet<&str> = system
            .tools_added
            .iter()
            .map(|tool| tool.name.as_str())
            .collect();
        for removed in &system.tools_removed {
            self.strict_tools.retain(|tool| tool.name != removed.name);
            // A new definition under the same name replaces the old one, so
            // no removal is needed (pi `tool_removal` redefinition rule).
            if redefined.contains(removed.name.as_str()) {
                continue;
            }
            blocks.push(serde_json::json!({
                "type": "tool_removal",
                "tool": {"type": "tool_reference", "name": removed.name},
            }));
        }
        if !system.tools_added.is_empty() {
            let (tools, _, strict_tools) = self.provider.compile_wire_tools(
                &system.tools_added,
                self.supports_strict,
                self.eager_input,
                self.disable_preferred_strict,
            )?;
            self.preferred_strict_names
                .extend(preferred_strict_names(&strict_tools));
            self.strict_tools
                .retain(|tool| !redefined.contains(tool.name.as_str()));
            self.strict_tools.extend(strict_tools);
            for definition in tools {
                blocks.push(serde_json::json!({
                    "type": "tool_addition",
                    "tool": {"type": "tool_definition", "definition": definition},
                }));
            }
        }
        Ok(blocks)
    }
}

impl Provider for AnthropicMessagesWireAdapter {
    fn validate_simple_options(
        &self,
        model: &ModelInfo,
        _options: &crate::api::contract::SimpleOptions,
    ) -> Result<(), ProviderError> {
        validate_complete_anthropic_record(model)
    }

    fn stream_prepared(
        &self,
        request: Request,
        resolved: crate::auth::ResolvedAuth,
    ) -> EventStream {
        crate::models::drive_resolved_call(Arc::new(self.clone()), request, resolved)
    }

    /// The acquisition owner's per-attempt entry (task 20.11): the rebuilt
    /// strict-downgrade variant arrives here with its own payload-variant
    /// label; ordinary attempts keep the frozen ordinary payload.
    fn stream_attempt(
        &self,
        request: Request,
        resolved: crate::auth::ResolvedAuth,
        attempt: crate::provider::AttemptContext,
    ) -> EventStream {
        self.stream_dispatch(request, resolved, attempt)
    }

    fn id(&self) -> &str {
        &self.provider_id
    }

    fn models(&self) -> &[ModelInfo] {
        &self.models
    }

    fn replace_model_catalog(&mut self, models: Vec<ModelInfo>) -> Result<(), ProviderError> {
        self.models = models;
        Ok(())
    }
}

impl AnthropicRouteContext {
    /// Compile a neutral Anthropic Messages request through the canonical wire
    /// adapter. This forwarding method keeps existing fixture-level helpers
    /// small while the profile itself stores no wire state.
    pub fn build_request_body(
        &self,
        request: &Request,
    ) -> Result<serde_json::Value, ProviderError> {
        AnthropicMessagesWireAdapter::new(self.clone()).build_request_body(request)
    }

    /// Map a raw Anthropic SSE body through the canonical wire adapter.
    pub fn stream_from_sse(&self, sse_body: &str, cancel: CancellationToken) -> EventStream {
        AnthropicMessagesWireAdapter::new(self.clone()).stream_from_sse(sse_body, cancel)
    }
}

impl Provider for AnthropicRouteContext {
    fn validate_simple_options(
        &self,
        model: &ModelInfo,
        _options: &crate::api::contract::SimpleOptions,
    ) -> Result<(), ProviderError> {
        validate_complete_anthropic_record(model)
    }

    fn stream_model_resource_attempt(
        &self,
        model: ModelInfo,
        options: crate::api::contract::SimpleOptions,
        request: Request,
        auth: crate::auth::ResolvedAuth,
        attempt: crate::provider::AttemptContext,
        resources: Option<crate::codex_resources::CallResourceLease>,
    ) -> EventStream {
        let mut profile = self.clone();
        profile.models = vec![model];
        let configured = AnthropicMessagesWireAdapter::with_options(
            profile,
            AnthropicMessagesOptions::from_simple(&options),
        );
        configured.stream_resource_attempt(request, auth, attempt, resources)
    }

    fn stream_prepared(
        &self,
        request: Request,
        resolved: crate::auth::ResolvedAuth,
    ) -> EventStream {
        AnthropicMessagesWireAdapter::new(self.clone()).stream_prepared(request, resolved)
    }

    fn stream_attempt(
        &self,
        request: Request,
        resolved: crate::auth::ResolvedAuth,
        attempt: crate::provider::AttemptContext,
    ) -> EventStream {
        AnthropicMessagesWireAdapter::new(self.clone()).stream_attempt(request, resolved, attempt)
    }

    fn id(&self) -> &str {
        &self.provider_id
    }

    fn models(&self) -> &[ModelInfo] {
        &self.models
    }

    fn replace_model_catalog(&mut self, models: Vec<ModelInfo>) -> Result<(), ProviderError> {
        self.models = models;
        Ok(())
    }
}

/// The public anthropic-messages direct adapter registered through
/// [`crate::Models::register_chat_api`] (task 20.39). Each dispatch clones
/// its immutable provider configuration; native options never mutate a
/// registered provider.
pub struct AnthropicMessagesChatApi {
    api_id: crate::types::ApiId,
    provider: Arc<AnthropicRouteContext>,
    model: ModelInfo,
}

impl std::fmt::Debug for AnthropicMessagesChatApi {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AnthropicMessagesChatApi")
            .field("api_id", &self.api_id)
            .finish_non_exhaustive()
    }
}

impl AnthropicMessagesChatApi {
    /// Bind a complete Chat record. Wrong-wire or invalid records fail
    /// before authentication or network activity.
    pub fn new(
        provider: Arc<AnthropicRouteContext>,
        model: ModelInfo,
    ) -> Result<Self, crate::provider::ProviderError> {
        validate_complete_anthropic_record(&model)?;
        Ok(Self {
            api_id: crate::types::ApiId::new("anthropic-messages"),
            provider,
            model,
        })
    }

    fn configured(
        &self,
        model: ModelInfo,
        options: AnthropicMessagesOptions,
    ) -> AnthropicMessagesWireAdapter {
        let mut profile = (*self.provider).clone();
        profile.models = vec![model];
        AnthropicMessagesWireAdapter::with_options(profile, options)
    }
}

/// One complete, wire-valid Chat model record or a typed failure.
fn validate_complete_anthropic_record(
    model: &ModelInfo,
) -> Result<(), crate::provider::ProviderError> {
    if model.wire_api != crate::model_info::WireApi::AnthropicMessages
        || model.id.trim().is_empty()
        || model.validate().is_err()
    {
        return Err(crate::provider::ProviderError::Config(
            crate::provider::ProviderErrorSummary::attested_static(
                "anthropic-messages adapters require a valid complete Chat model record",
            ),
        ));
    }
    if let Some(base) = model.base_url.as_deref() {
        let valid = url::Url::parse(base)
            .is_ok_and(|url| matches!(url.scheme(), "http" | "https") && url.host_str().is_some());
        if !valid {
            return Err(ProviderError::Config(
                ProviderErrorSummary::attested_static(
                    "The selected model requires an absolute HTTP or HTTPS API base URL",
                ),
            ));
        }
    }
    Ok(())
}

impl crate::api::contract::ChatApi<AnthropicMessagesOptions> for AnthropicMessagesChatApi {
    fn validate_simple_options(
        &self,
        model: &ModelInfo,
        _options: &crate::api::contract::SimpleOptions,
    ) -> Result<(), crate::provider::ProviderError> {
        validate_complete_anthropic_record(model)
    }

    fn api_id(&self) -> &crate::types::ApiId {
        &self.api_id
    }

    fn provider_id(&self) -> &str {
        &self.provider.provider_id
    }

    fn complete_record(&self) -> ModelInfo {
        self.model.clone()
    }

    fn simple_options(&self) -> AnthropicMessagesOptions {
        AnthropicMessagesOptions::from_simple(&crate::api::contract::SimpleOptions::default())
    }

    fn simple_options_for(
        &self,
        options: &crate::api::contract::SimpleOptions,
    ) -> AnthropicMessagesOptions {
        AnthropicMessagesOptions::from_simple(options)
    }

    fn session_resources(&self) -> Option<&dyn crate::codex_resources::SessionResourceOwner> {
        None
    }

    fn validate_native_request(
        &self,
        model: &ModelInfo,
        _request: &Request,
        options: &AnthropicMessagesOptions,
    ) -> Result<(), crate::provider::ProviderError> {
        validate_complete_anthropic_record(model)?;
        // Native effort fails typed preflight on unsupported levels; the
        // neutral entry clamps instead.
        if let Some(level) = options.effort
            && model.thinking_level_map.resolve(level).is_err()
        {
            return Err(crate::provider::ProviderError::Config(
                crate::provider::ProviderErrorSummary::sanitized(format!(
                    "anthropic-messages native options reject unsupported thinking level {level:?}"
                )),
            ));
        }
        Ok(())
    }

    fn stream_prepared(
        &self,
        request: Request,
        options: AnthropicMessagesOptions,
        auth: crate::auth::ResolvedAuth,
    ) -> EventStream {
        self.stream_model_resource_prepared(self.model.clone(), request, options, auth, None)
    }

    fn stream_resource_prepared(
        &self,
        request: Request,
        options: AnthropicMessagesOptions,
        auth: crate::auth::ResolvedAuth,
        resources: Option<crate::codex_resources::CallResourceLease>,
    ) -> EventStream {
        self.stream_model_resource_prepared(self.model.clone(), request, options, auth, resources)
    }

    fn stream_model_resource_prepared(
        &self,
        model: ModelInfo,
        mut request: Request,
        options: AnthropicMessagesOptions,
        auth: crate::auth::ResolvedAuth,
        resources: Option<crate::codex_resources::CallResourceLease>,
    ) -> EventStream {
        if let Err(error) = self.validate_native_request(&model, &request, &options) {
            return Box::pin(futures_util::stream::once(async move { Err(error) }));
        }
        if !options.is_simple() {
            // Native thinking owns the wire projection; the neutral fields
            // are unused on this path (the simple entry clamps at
            // `Models::stream_simple` before dispatch).
            request.thinking = Default::default();
        }
        let provider = self.configured(model, options);
        if resources.is_none() {
            return provider.stream_prepared(request, auth);
        }
        let attempt = request.callbacks.inherited_attempt().unwrap_or_else(|| {
            crate::provider::AttemptContext {
                invocation_id: uuid::Uuid::new_v4().to_string(),
                attempt: 1,
                max_attempts: 1,
                payload_variant: crate::provider::PayloadVariant::Ordinary,
            }
        });
        provider.stream_resource_attempt(request, auth, attempt, resources)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::{
        AssistantContent, AssistantMessage, ImageSource, InputContent, MediaType, Message,
        OutputContent, ToolCall, UserMessage,
    };
    use crate::stream::{StopReason, Usage};

    fn test_assistant_msg(content: Vec<AssistantContent>) -> Message {
        Message::Assistant(AssistantMessage {
            projection: None,
            content,
            api: crate::ApiKind::Anthropic,
            provider: "anthropic".into(),
            model: "claude-sonnet-4-5-20250514".into(),
            response_model: None,
            wire: Some(crate::model_info::WireApi::AnthropicMessages),
            response_id: None,
            usage: Usage::default(),
            stop_reason: StopReason::Stop,
            error_message: None,
            timestamp_ms: 0,
            diagnostics: Vec::new(),
            duration_ms: None,
            raw_stop_reason: None,
            provider_thinking_level: None,
            deferred: None,
        })
    }

    #[test]
    fn serialize_tool_call_input_is_json_object() {
        let msg = test_assistant_msg(vec![AssistantContent::ToolCall {
            tool_call: ToolCall {
                id: "tc_1".into(),
                name: "read".into(),
                arguments: r#"{"path":"/tmp/foo.txt"}"#.into(),
                namespace: None,
                arguments_error: None,
                signature: None,
            },
        }]);

        let serialized = serialize_messages(
            &[msg],
            false,
            &serde_json::Value::Null,
            true,
            false,
            None,
            None,
        )
        .unwrap();
        let input = &serialized[0]["content"][0]["input"];
        assert!(input.is_object(), "input must be JSON object, got: {input}");
        assert_eq!(input["path"], "/tmp/foo.txt");
    }

    #[test]
    fn malformed_args_become_failure_context_not_empty_object() {
        // A proposal without a result has unknown effects. An object-only
        // wire receives that fact as context rather than a fabricated call.
        let msg = test_assistant_msg(vec![AssistantContent::ToolCall {
            tool_call: ToolCall {
                id: "tc_2".into(),
                name: "bash".into(),
                arguments: "not valid json".into(),
                namespace: None,
                arguments_error: None,
                signature: None,
            },
        }]);

        let replay = crate::replay::project_replay(
            &[msg],
            &crate::replay::ReplayRoute {
                wire: crate::model_info::WireApi::AnthropicMessages,
                provider: "anthropic".into(),
                model: "claude-sonnet-4-5-20250514".into(),
                supports_images: true,
            },
            crate::replay::ReplayProjection::NativeOrCollapse,
        )
        .unwrap();
        let serialized = serialize_messages(
            &replay.messages,
            false,
            &serde_json::Value::Null,
            true,
            false,
            None,
            None,
        )
        .unwrap();
        let body = serde_json::to_string(&serialized).unwrap();
        assert!(body.contains("Result unavailable"));
        assert!(body.contains("execution effect is unknown"));
        assert!(!body.contains("not-executed"));
        assert!(!body.contains("\"tool_use\""));
    }

    #[test]
    fn non_object_json_args_become_failure_contexts() {
        for (label, args) in [
            ("null", "null"),
            ("array", "[1,2]"),
            ("string", r#""hello""#),
            ("number", "42"),
            ("boolean", "true"),
        ] {
            let msg = test_assistant_msg(vec![AssistantContent::ToolCall {
                tool_call: ToolCall {
                    id: "tc".into(),
                    name: "test".into(),
                    arguments: args.into(),
                    namespace: None,
                    arguments_error: None,
                    signature: None,
                },
            }]);

            for known_non_execution in [false, true] {
                let mut messages = vec![msg.clone()];
                if known_non_execution {
                    messages.push(Message::ToolResult(crate::message::ToolResultMessage {
                        tool_call_id: "tc".into(),
                        tool_name: "test".into(),
                        content: vec![OutputContent::Text {
                            text: "private diagnostic".into(),
                        }],
                        details: None,
                        is_error: true,
                        not_executed: Some(
                            crate::message::ToolNotExecutedReason::NonObjectArguments,
                        ),
                        truncated: false,
                        timestamp_ms: 0,
                    }));
                }
                let replay = crate::replay::project_replay(
                    &messages,
                    &crate::replay::ReplayRoute {
                        wire: crate::model_info::WireApi::AnthropicMessages,
                        provider: "anthropic".into(),
                        model: "claude-sonnet-4-5-20250514".into(),
                        supports_images: true,
                    },
                    crate::replay::ReplayProjection::NativeOrCollapse,
                )
                .unwrap();
                let serialized = serialize_messages(
                    &replay.messages,
                    false,
                    &serde_json::Value::Null,
                    true,
                    false,
                    None,
                    None,
                )
                .unwrap();
                let body = serde_json::to_string(&serialized).unwrap();
                if known_non_execution {
                    assert!(
                        body.contains(crate::replay::MALFORMED_PROPOSAL_NOTE_PREFIX),
                        "{label}"
                    );
                    assert!(body.contains("non_object_arguments"));
                } else {
                    assert!(body.contains("Result unavailable"), "{label}");
                    assert!(body.contains("execution effect is unknown"));
                    assert!(!body.contains("not-executed"));
                }
                assert!(!body.contains("private diagnostic"));
                assert!(
                    !body.contains("\"tool_use\""),
                    "{label}: no fabricated call"
                );
            }
        }
    }

    // -----------------------------------------------------------------------
    // Cache-control marker tests (task 14.4)
    // -----------------------------------------------------------------------

    /// Build a test AnthropicProvider whose models have cache capabilities.
    fn cache_capable_provider() -> AnthropicRouteContext {
        AnthropicRouteContext::with_client(
            Some("https://api.anthropic.com".into()),
            Arc::new(crate::http::HttpClient::new()),
        )
    }

    fn make_request(cache_retention: CacheRetention) -> Request {
        Request {
            projection: Default::default(),
            transport: Default::default(),
            model: "anthropic:claude-sonnet-4-5-20250514".into(),
            context: crate::transcript::normalize_context(crate::transcript::Context {
                system_prompt: Some("You are a test assistant.".into()),
                messages: vec![
                    Message::User(UserMessage {
                        content: vec![crate::message::InputContent::Text {
                            text: "Hello".into(),
                        }],
                        timestamp_ms: 0,
                    }),
                    Message::Assistant(AssistantMessage {
                        projection: None,
                        content: vec![AssistantContent::Text {
                            text: "Hi there!".into(),
                            signature: None,
                        }],
                        api: crate::ApiKind::Anthropic,
                        provider: "anthropic".into(),
                        model: "claude-sonnet-4-5-20250514".into(),
                        response_model: None,
                        wire: None,
                        response_id: None,
                        usage: crate::stream::Usage::unknown(),
                        stop_reason: crate::stream::StopReason::Stop,
                        error_message: None,
                        timestamp_ms: 0,
                        diagnostics: Vec::new(),
                        duration_ms: None,
                        raw_stop_reason: None,
                        provider_thinking_level: None,
                        deferred: None,
                    }),
                ],
                tools: vec![crate::message::ToolDef {
                    name: "greet".into(),
                    description: "Say hello".into(),
                    input_schema: serde_json::json!({"type": "object"}),
                    constrained_sampling: None,
                }],
            })
            .expect("valid context declarations"),
            max_tokens: Some(100),
            temperature: None,
            sampling_params: Default::default(),
            thinking: crate::provider::ThinkingConfig::default(),
            stop_sequences: vec![],
            metadata: None,
            cancel: tokio_util::sync::CancellationToken::new(),
            timeout: None,
            extra_headers: vec![],
            cache_retention,
            session_id: None,
            telemetry_context: None,
            callbacks: Default::default(),
        }
    }

    #[test]
    fn cache_control_long_ttl_marks_system_and_tools_when_transcript_ends_with_assistant() {
        let provider = cache_capable_provider();
        let request = make_request(CacheRetention::Long);
        let body = provider.build_request_body(&request).unwrap();

        // System prompt wrapped as array with cache_control
        let system = &body["system"];
        assert!(system.is_array(), "system must be array when caching");
        let sys_block = &system[0];
        assert_eq!(sys_block["type"], "text");
        assert_eq!(sys_block["cache_control"]["type"], "ephemeral");
        assert_eq!(sys_block["cache_control"]["ttl"], "1h");

        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs.last().unwrap()["role"], "assistant");
        for message in msgs {
            assert!(message["content"][0].get("cache_control").is_none());
        }

        // Last tool has cache_control
        let tools = body["tools"].as_array().unwrap();
        let last_tool = tools.last().unwrap();
        assert_eq!(last_tool["cache_control"]["type"], "ephemeral");
        assert_eq!(last_tool["cache_control"]["ttl"], "1h");
    }

    #[test]
    fn cache_control_short_uses_ephemeral_no_ttl() {
        let provider = cache_capable_provider();
        let request = make_request(CacheRetention::Short);
        let body = provider.build_request_body(&request).unwrap();

        let system = &body["system"];
        assert!(system.is_array());
        assert!(
            system[0]["cache_control"]["ttl"].is_null(),
            "Short retention should not have ttl field"
        );
        assert_eq!(system[0]["cache_control"]["type"], "ephemeral");
    }

    #[test]
    fn cache_control_disabled_suppresses_all_markers() {
        let provider = cache_capable_provider();
        let request = make_request(CacheRetention::Disabled);
        let body = provider.build_request_body(&request).unwrap();

        assert_eq!(body["system"][0]["type"], "text");
        assert!(body["system"][0].get("cache_control").is_none());

        // No cache_control on any content block
        let msgs = body["messages"].as_array().unwrap();
        for msg in msgs {
            for block in msg["content"].as_array().unwrap() {
                assert!(
                    block["cache_control"].is_null(),
                    "cache_control must be absent when Disabled"
                );
            }
        }

        // No cache_control on tools
        if let Some(tools) = body["tools"].as_array() {
            for tool in tools {
                assert!(tool["cache_control"].is_null());
            }
        }
    }

    #[test]
    fn cache_control_none_preserves_provider_default_markers() {
        let provider = cache_capable_provider();
        let request = make_request(CacheRetention::None);
        let body = provider.build_request_body(&request).unwrap();

        assert_eq!(body["system"][0]["cache_control"]["type"], "ephemeral");
        assert!(
            body["system"][0]["cache_control"].get("ttl").is_none(),
            "provider-default markers use the ordinary ephemeral retention"
        );
    }

    #[test]
    fn cache_control_marks_a_trailing_image_without_marking_earlier_messages() {
        let provider = cache_capable_provider();
        let mut request = make_request(CacheRetention::Short);
        let messages = vec![
            Message::User(UserMessage {
                content: vec![InputContent::Text {
                    text: "older user text".into(),
                }],
                timestamp_ms: 0,
            }),
            test_assistant_msg(vec![AssistantContent::Text {
                text: "older assistant text".into(),
                signature: None,
            }]),
            Message::User(UserMessage {
                content: vec![InputContent::Image {
                    source: ImageSource::Url {
                        url: "https://example.test/image.png".into(),
                    },
                    media_type: MediaType::Png,
                }],
                timestamp_ms: 0,
            }),
        ];
        request.context = crate::transcript::normalize_context(crate::transcript::Context {
            messages,
            ..crate::transcript::Context::default()
        })
        .expect("valid context declarations");

        let body = provider.build_request_body(&request).unwrap();
        let user = &body["messages"][2]["content"][0];
        assert_eq!(user["type"], "image");
        assert_eq!(user["cache_control"]["type"], "ephemeral");
        for earlier in [0, 1] {
            assert!(
                body["messages"][earlier]["content"][0]
                    .get("cache_control")
                    .is_none()
            );
        }
    }

    #[test]
    fn cache_control_unknown_model_emits_no_markers() {
        let provider = cache_capable_provider();
        let mut request = make_request(CacheRetention::Long);
        request.model = "anthropic:unknown-model".into();
        let body = provider.build_request_body(&request).unwrap();

        // Unknown model has no capabilities, so no cache markers
        assert_eq!(body["system"][0]["type"], "text");
        assert!(body["system"][0].get("cache_control").is_none());
    }
}

#[cfg(test)]
mod framing_tests {
    use super::drain_sse_events;

    #[test]
    fn invalid_utf8_byte_in_frame_is_replaced_and_frame_parses() {
        let mut frame: Vec<u8> = br#"event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"a"#
            .to_vec();
        frame.push(0x80);
        frame.extend_from_slice(
            br#"b"}}

"#,
        );
        let events =
            drain_sse_events(&mut frame, false, false).expect("frames parse with replacement");
        assert_eq!(events.len(), 1);
        assert!(matches!(
            events[0],
            (
                super::TransportParsedEvent::Public(super::ParsedEvent::Valid(_)),
                Some(_)
            )
        ));
        assert!(frame.is_empty(), "complete frame drained");
    }
}
