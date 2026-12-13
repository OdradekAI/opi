//! Shared OpenAI Responses wire mapping for API adapters.
//!
//! This crate-private module owns protocol projection, SSE framing and typed
//! event mapping reused by the OpenAI Chat, OpenAI Responses, Codex and Azure
//! adapters. It deliberately contains no provider profile, endpoint or auth
//! configuration; those belong to the owning API/profile modules.

use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;

use crate::constrained_sampling::{
    GRAMMAR_INPUT_END, GrammarInputBuffer, append_grammar_tool_input_delta,
};
use crate::message::{
    AssistantContent, AssistantMessage, CODEX_END_TURN_DIAGNOSTIC, OutputContent,
    TOOL_ERROR_MARKER, ToolCall,
};
use crate::model_info::{ModelPricing, WireApi, calculate_cost_tiered};
use crate::provider::{ProviderError, ProviderErrorSummary};
use crate::retry::{CallErrorClassification, classify_whole_call_error};
use crate::stream::{
    AssistantDiagnostic, AssistantStreamEvent, StopReason, ToolCallDeltaPartial, Usage,
};
use crate::streaming_json::{DecodedStringField, text::DraftText};

/// Default public diagnostic for a Responses stream error.
const OPENAI_RESPONSES_STREAM_ERROR: &str = "openai responses stream error";

/// One parsed Server-Sent Events frame.
pub(crate) struct SseFrame {
    pub(crate) event: String,
    pub(crate) data: String,
}

/// Result of decoding one Responses frame.
pub(crate) enum ParsedEvent {
    Valid(ResponsesEvent),
    UsageError(String),
    Malformed {
        // Raw upstream frame/error detail is captured only to detect the
        // malformed condition; it is deliberately never propagated into a
        // public or persisted error message (C6 redaction).
        #[expect(dead_code)]
        data: String,
        #[expect(dead_code)]
        error: String,
    },
}

/// Parse complete SSE text into frames.
pub(crate) fn parse_sse_frames(input: &str) -> impl Iterator<Item = SseFrame> + '_ {
    let mut lines = input.split('\n').peekable();
    std::iter::from_fn(move || {
        let mut event = String::new();
        let mut data: Vec<String> = Vec::new();
        loop {
            match lines.next() {
                Some(line) if line.starts_with(':') => continue,
                Some(line) if line.trim_end_matches('\r').is_empty() => {
                    if !data.is_empty() {
                        return Some(SseFrame {
                            event: if event.is_empty() {
                                "message".into()
                            } else {
                                event
                            },
                            data: data.join("\n"),
                        });
                    }
                }
                Some(line) => {
                    let line = line.trim_end_matches('\r');
                    let (field, value) = if let Some(index) = line.find(':') {
                        let value = if line.get(index + 1..index + 2) == Some(" ") {
                            &line[index + 2..]
                        } else {
                            &line[index + 1..]
                        };
                        (&line[..index], value)
                    } else {
                        (line, "")
                    };
                    match field {
                        "event" => event = value.into(),
                        "data" => data.push(value.into()),
                        _ => {}
                    }
                }
                None => {
                    if data.is_empty() {
                        return None;
                    }
                    return Some(SseFrame {
                        event: if event.is_empty() {
                            "message".into()
                        } else {
                            event
                        },
                        data: data.join("\n"),
                    });
                }
            }
        }
    })
}

#[derive(Debug, Deserialize)]
struct RawResponseEvent {
    // Canonical Responses/Codex SSE is data-only: the frame type lives in the
    // JSON `type` field rather than the SSE `event:` line.
    r#type: Option<String>,
    response: Option<RawResponse>,
    output_index: Option<usize>,
    content_index: Option<usize>,
    item: Option<RawOutputItem>,
    delta: Option<String>,
    arguments: Option<String>,
    text: Option<String>,
    code: Option<Value>,
    message: Option<Value>,
    error: Option<Value>,
    /// The final raw input of a grammar custom-tool call
    /// (`response.custom_tool_call_input.done`).
    #[serde(default)]
    input: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawResponse {
    id: Option<String>,
    model: Option<String>,
    output: Option<Vec<RawOutputItem>>,
    usage: Option<RawUsage>,
    service_tier: Option<String>,
    status: Option<Value>,
    incomplete_details: Option<serde_json::Value>,
    end_turn: Option<Value>,
    error: Option<serde_json::Value>,
}

impl RawResponse {
    fn incomplete_reason(&self) -> Option<&str> {
        self.incomplete_details
            .as_ref()
            .and_then(|details| details.get("reason"))
            .and_then(Value::as_str)
            .filter(|reason| !reason.is_empty())
    }
}

#[derive(Debug, Deserialize)]
struct RawOutputItem {
    r#type: Option<String>,
    id: Option<String>,
    phase: Option<serde_json::Value>,
    call_id: Option<String>,
    name: Option<String>,
    status: Option<String>,
    arguments: Option<String>,
    /// The raw input string of a `custom_tool_call` item (grammar tools).
    #[serde(default)]
    input: Option<String>,
    /// Reasoning-item summary parts (task 20.37).
    #[serde(default)]
    summary: Option<Vec<RawSummaryPart>>,
    /// Reasoning-item raw content parts (task 20.37).
    #[serde(default)]
    content: Option<Vec<RawContentPart>>,
    /// Encrypted reasoning carried for stateless replay (task 20.37).
    #[serde(default)]
    encrypted_content: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawSummaryPart {
    text: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawContentPart {
    text: Option<String>,
    refusal: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawUsage {
    input_tokens: Option<u32>,
    output_tokens: Option<u32>,
    total_tokens: Option<u64>,
    input_tokens_details: Option<RawInputTokenDetails>,
    #[serde(default)]
    output_tokens_details: Option<RawOutputTokenDetails>,
}

#[derive(Debug, Deserialize)]
struct RawInputTokenDetails {
    cached_tokens: Option<u32>,
    cache_write_tokens: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct RawOutputTokenDetails {
    #[serde(default)]
    reasoning_tokens: Option<u64>,
}

pub(crate) enum ResponsesEvent {
    Created {
        model: Option<String>,
        id: Option<String>,
    },
    OutputItemAdded {
        output_index: usize,
        item: RawOutputItemOwned,
    },
    ContentPartAdded,
    TextDelta {
        output_index: usize,
        delta: String,
    },
    TextDone,
    CodexTextDone {
        output_index: usize,
        id: Option<String>,
        phase: Option<String>,
        text: Option<String>,
    },
    FunctionCallDelta {
        output_index: usize,
        delta: String,
    },
    FunctionCallArgumentsDone {
        output_index: usize,
        arguments: String,
    },
    /// A grammar custom-tool input delta (task 20.11): the raw wire input
    /// grows by `delta`.
    CustomToolCallInputDelta {
        output_index: usize,
        delta: String,
    },
    /// Reasoning summary text grew by `delta` (task 20.37).
    ReasoningSummaryTextDelta {
        output_index: usize,
        delta: String,
    },
    /// Raw reasoning content text grew by `delta` (task 20.37).
    ReasoningTextDelta {
        output_index: usize,
        delta: String,
    },
    /// One reasoning summary part finished; parts join with a blank line
    /// (task 20.37).
    ReasoningSummaryPartDone {
        output_index: usize,
    },
    /// The final raw input of a grammar custom-tool call.
    CustomToolCallInputDone {
        output_index: usize,
        input: String,
    },
    OutputItemDone {
        output_index: usize,
        item: RawOutputItemOwned,
    },
    Completed {
        usage: Option<Usage>,
        raw_stop_reason: Option<String>,
        completion: ResponseCompletion,
        end_turn: Option<bool>,
        model: Option<String>,
        id: Option<String>,
        output: Vec<RawOutputItemOwned>,
    },
    /// A benign or unrecognized frame that must not advance or terminate the
    /// stream: unhandled lifecycle events, the `[DONE]` sentinel, and
    /// future protocol extensions.
    Ignore,
    Error {
        raw_stop_reason: Option<String>,
        summary: &'static str,
    },
}

pub(crate) enum ResponseCompletion {
    Stop,
    Length,
    Error(&'static str),
}

#[derive(Debug, Clone)]
pub(crate) struct RawOutputItemOwned {
    item_type: String,
    id: Option<String>,
    call_id: Option<String>,
    name: Option<String>,
    status: Option<String>,
    arguments: Option<String>,
    input: Option<String>,
    /// Serialized reasoning item for signature replay: the id plus every
    /// captured reasoning field that was present on the wire (task 20.37).
    reasoning_signature: Option<String>,
    /// Raw encrypted reasoning payload (task 20.37): terminal-output
    /// backfill matches it onto reasoning blocks missing the field.
    encrypted_content: Option<String>,
}

/// Serialize the persisted reasoning item for signature replay (task
/// 20.37). The Rust signature is the deliberate subset a stateless replay
/// needs (id, summary, content, encrypted payload); unknown upstream
/// fields are not fabricated.
fn reasoning_signature(item: &RawOutputItem) -> Option<String> {
    if item.r#type.as_deref() != Some("reasoning") {
        return None;
    }
    let mut value = serde_json::json!({"type": "reasoning"});
    if let Some(id) = &item.id {
        value["id"] = serde_json::json!(id);
    }
    if let Some(encrypted) = &item.encrypted_content {
        value["encrypted_content"] = serde_json::json!(encrypted);
    }
    if let Some(summary) = &item.summary {
        value["summary"] = serde_json::Value::Array(
            summary
                .iter()
                .map(|part| serde_json::json!({"type": "summary_text", "text": part.text}))
                .collect(),
        );
    }
    if let Some(content) = &item.content {
        value["content"] = serde_json::Value::Array(
            content
                .iter()
                .map(|part| serde_json::json!({"type": "reasoning_text", "text": part.text}))
                .collect(),
        );
    }
    Some(value.to_string())
}

fn owned_item(item: RawOutputItem) -> RawOutputItemOwned {
    let reasoning_signature = reasoning_signature(&item);
    RawOutputItemOwned {
        item_type: item.r#type.unwrap_or_default(),
        id: item.id,
        call_id: item.call_id,
        name: item.name,
        status: item.status,
        arguments: item.arguments,
        input: item.input,
        reasoning_signature,
        encrypted_content: item.encrypted_content,
    }
}

fn codex_text_phase(phase: &str) -> bool {
    matches!(phase, "commentary" | "final_answer")
}

fn apply_codex_text_signature(
    item: &mut serde_json::Value,
    signature: Option<&str>,
    message_index: usize,
    text_index: usize,
) {
    let parsed = signature
        .filter(|value| value.starts_with('{'))
        .and_then(|value| serde_json::from_str::<serde_json::Value>(value).ok())
        .filter(|value| value["v"].as_f64() == Some(1.0) && value["id"].is_string());
    // Unrecognized structured signatures retain their legacy string
    // interpretation. An empty v1 ID can still carry a recognized phase.
    let id = parsed
        .as_ref()
        .and_then(|value| value["id"].as_str())
        .or(signature);
    item["id"] = match id.filter(|id| !id.is_empty()) {
        Some(id) if id.encode_utf16().take(65).count() > 64 => {
            serde_json::json!(format!("msg_{}", crate::identity::short_hash(id)))
        }
        Some(id) => serde_json::json!(id),
        None if text_index == 0 => serde_json::json!(format!("msg_pi_{message_index}")),
        None => serde_json::json!(format!("msg_pi_{message_index}_{text_index}")),
    };
    if let Some(phase) = parsed
        .as_ref()
        .and_then(|value| value["phase"].as_str())
        .filter(|phase| codex_text_phase(phase))
    {
        item["phase"] = serde_json::json!(phase);
    }
}

impl ResponsesEvent {
    fn decode(
        payload: &str,
        sse_event: &str,
        provider: &str,
        wire: Option<WireApi>,
    ) -> ParsedEvent {
        // Real Responses/Codex streams terminate with the `data: [DONE]`
        // sentinel, which carries no JSON payload and is redundant with the
        // `response.completed`/`response.incomplete` terminal frame. Treat it
        // as a no-op rather than a malformed frame.
        if payload.trim() == "[DONE]" {
            return ParsedEvent::Valid(Self::Ignore);
        }
        let data: RawResponseEvent = match serde_json::from_str(payload) {
            Ok(data) => data,
            Err(error) => {
                return ParsedEvent::Malformed {
                    data: payload.to_owned(),
                    error: error.to_string(),
                };
            }
        };
        let codex = wire == Some(WireApi::OpenAiCodexResponses);
        // Canonical Responses/Codex SSE is data-only (the event type lives in
        // the JSON `type` field). Prefer it and fall back to the SSE `event:`
        // name only when the server emits one. The parser defaults an absent
        // name to "message", which is never a real Responses event, so a
        // typeless data-only frame falls through to the ignore arm below.
        let event_name: &str = data
            .r#type
            .as_deref()
            .filter(|name| !name.is_empty())
            .unwrap_or(sse_event);
        let codex_terminal = codex
            && matches!(
                event_name,
                "response.done" | "response.completed" | "response.incomplete"
            );
        let response = data.response.as_ref();
        let status_value = response.and_then(|response| response.status.as_ref());
        let status = status_value.and_then(Value::as_str);
        // Only Codex's three completion envelopes normalize non-string statuses.
        if !codex_terminal && status_value.is_some() && status.is_none() {
            return ParsedEvent::Malformed {
                data: payload.to_owned(),
                error: "expected a string response status".into(),
            };
        }
        // The Responses SDK treats a named error or an error envelope as a
        // failure before dispatching the JSON event type. Codex uses its own
        // decoder and only reads the envelope fields on a typed error.
        if !codex && (sse_event == "error" || data.error.as_ref().is_some_and(Value::is_object)) {
            return ParsedEvent::Valid(Self::Error {
                raw_stop_reason: None,
                summary: sdk_error_summary(provider, &data),
            });
        }
        match event_name {
            "response.created" => ParsedEvent::Valid(Self::Created {
                model: data
                    .response
                    .as_ref()
                    .and_then(|response| response.model.clone()),
                id: data
                    .response
                    .as_ref()
                    .and_then(|response| response.id.clone()),
            }),
            "response.output_item.added" => match data.item {
                Some(item)
                    if item.r#type.as_deref() == Some("function_call")
                        && data.output_index.is_none() =>
                {
                    ParsedEvent::Valid(Self::Ignore)
                }
                Some(item) => ParsedEvent::Valid(Self::OutputItemAdded {
                    output_index: data.output_index.unwrap_or(0),
                    item: owned_item(item),
                }),
                None => ParsedEvent::Malformed {
                    data: payload.to_owned(),
                    error: "missing 'item' field in output_item.added".into(),
                },
            },
            "response.content_part.added" => {
                let _ = (data.output_index, data.content_index);
                ParsedEvent::Valid(Self::ContentPartAdded)
            }
            "response.output_text.delta" | "response.refusal.delta"
                if codex || event_name == "response.output_text.delta" =>
            {
                let _ = data.content_index;
                ParsedEvent::Valid(Self::TextDelta {
                    output_index: data.output_index.unwrap_or(0),
                    delta: data.delta.unwrap_or_default(),
                })
            }
            "response.output_text.done" => {
                let _ = (data.output_index, data.content_index, data.text);
                ParsedEvent::Valid(Self::TextDone)
            }
            "response.function_call_arguments.delta" => match data.output_index {
                Some(output_index) => ParsedEvent::Valid(Self::FunctionCallDelta {
                    output_index,
                    delta: data.delta.unwrap_or_default(),
                }),
                None => ParsedEvent::Valid(Self::Ignore),
            },
            "response.function_call_arguments.done" => match (data.output_index, data.arguments) {
                (Some(output_index), Some(arguments)) => {
                    ParsedEvent::Valid(Self::FunctionCallArgumentsDone {
                        output_index,
                        arguments,
                    })
                }
                _ => ParsedEvent::Valid(Self::Ignore),
            },
            "response.reasoning_summary_text.delta" => {
                ParsedEvent::Valid(Self::ReasoningSummaryTextDelta {
                    output_index: data.output_index.unwrap_or(0),
                    delta: data.delta.unwrap_or_default(),
                })
            }
            "response.reasoning_text.delta" => ParsedEvent::Valid(Self::ReasoningTextDelta {
                output_index: data.output_index.unwrap_or(0),
                delta: data.delta.unwrap_or_default(),
            }),
            "response.reasoning_summary_part.done" => {
                ParsedEvent::Valid(Self::ReasoningSummaryPartDone {
                    output_index: data.output_index.unwrap_or(0),
                })
            }
            "response.custom_tool_call_input.delta" => {
                ParsedEvent::Valid(Self::CustomToolCallInputDelta {
                    output_index: data.output_index.unwrap_or(0),
                    delta: data.delta.unwrap_or_default(),
                })
            }
            "response.custom_tool_call_input.done" => {
                ParsedEvent::Valid(Self::CustomToolCallInputDone {
                    output_index: data.output_index.unwrap_or(0),
                    input: data.input.clone().unwrap_or_default(),
                })
            }
            "response.output_item.done" => match data.item {
                Some(item) if codex && item.r#type.as_deref() == Some("message") => {
                    ParsedEvent::Valid(Self::CodexTextDone {
                        output_index: data.output_index.unwrap_or(0),
                        id: item.id,
                        phase: item.phase.and_then(|phase| match phase {
                            Value::String(text) if codex_text_phase(&text) => Some(text),
                            _ => None,
                        }),
                        text: item.content.map(|parts| {
                            parts
                                .into_iter()
                                .filter_map(|part| part.text.or(part.refusal))
                                .collect()
                        }),
                    })
                }
                Some(item)
                    if item.r#type.as_deref() == Some("function_call")
                        && data.output_index.is_none() =>
                {
                    ParsedEvent::Valid(Self::Ignore)
                }
                Some(item) => ParsedEvent::Valid(Self::OutputItemDone {
                    output_index: data.output_index.unwrap_or(0),
                    item: owned_item(item),
                }),
                None => ParsedEvent::Valid(Self::Ignore),
            },
            "response.completed" | "response.incomplete" | "response.done"
                if codex_terminal || event_name != "response.done" =>
            {
                if codex_terminal && response.is_none() {
                    return ParsedEvent::Malformed {
                        data: payload.to_owned(),
                        error: "missing response on Codex terminal event".into(),
                    };
                }
                let reason = response.and_then(RawResponse::incomplete_reason);
                let (status, completion) = if codex_terminal {
                    Self::codex_completion(status, reason)
                } else {
                    (status, Self::responses_completion(status, reason))
                };
                let raw_stop_reason = Self::raw_stop_reason(status, reason);
                let end_turn = response
                    .and_then(|response| response.end_turn.as_ref())
                    .and_then(Value::as_bool)
                    .filter(|_| codex_terminal);
                let usage = match Self::parse_response_usage(&data) {
                    Ok(usage) => usage,
                    Err(error) => {
                        return ParsedEvent::UsageError(error);
                    }
                };
                let model = data
                    .response
                    .as_ref()
                    .and_then(|response| response.model.clone());
                let id = data
                    .response
                    .as_ref()
                    .and_then(|response| response.id.clone());
                let output = data
                    .response
                    .and_then(|response| response.output)
                    .unwrap_or_default()
                    .into_iter()
                    .map(owned_item)
                    .collect();
                ParsedEvent::Valid(Self::Completed {
                    usage,
                    raw_stop_reason,
                    completion,
                    end_turn,
                    model,
                    id,
                    output,
                })
            }
            "response.failed" => {
                let error = data
                    .response
                    .as_ref()
                    .and_then(|response| response.error.as_ref());
                let summary = failed_response_summary(provider, codex, error);
                ParsedEvent::Valid(Self::Error {
                    raw_stop_reason: status.map(str::to_owned),
                    summary,
                })
            }
            "error" => {
                let summary = match (codex, data.r#type.as_deref()) {
                    (true, Some("error")) => {
                        let (_, summary) = codex_stream_error(
                            provider,
                            data.code.as_ref(),
                            data.message.as_ref(),
                            data.error.as_ref(),
                        );
                        summary
                    }
                    (true, _) => OPENAI_RESPONSES_STREAM_ERROR,
                    (false, _) => {
                        let code = data
                            .code
                            .as_ref()
                            .and_then(Value::as_str)
                            .unwrap_or("undefined");
                        let message = data
                            .message
                            .as_ref()
                            .and_then(Value::as_str)
                            .unwrap_or("undefined");
                        stream_error_summary(provider, &format!("Error Code {code}: {message}"))
                    }
                };
                ParsedEvent::Valid(Self::Error {
                    raw_stop_reason: None,
                    summary,
                })
            }
            // Benign lifecycle, reasoning, function-call-finalization, and any
            // future protocol-extension events must NOT terminate the stream.
            // Recognized error envelopes and event types are handled above.
            _ => ParsedEvent::Valid(Self::Ignore),
        }
    }

    fn raw_stop_reason(status: Option<&str>, reason: Option<&str>) -> Option<String> {
        match reason {
            Some(reason) => Some(format!("{}.{reason}", status.unwrap_or("undefined"))),
            None => status.map(str::to_owned),
        }
    }

    fn responses_completion(status: Option<&str>, reason: Option<&str>) -> ResponseCompletion {
        use ResponseCompletion::{Error, Length, Stop};
        match status {
            Some("incomplete") => match reason {
                Some("max_output_tokens") => Length,
                Some("content_filter") => Error("Response incomplete: content_filter"),
                Some(_) => Error("Response incomplete: unrecognized provider reason"),
                None => Error("Response incomplete without a provider reason"),
            },
            Some("failed") => Error("Response failed"),
            Some("cancelled") => Error("Response cancelled"),
            _ => Stop,
        }
    }

    fn codex_completion<'a>(
        status: Option<&'a str>,
        reason: Option<&str>,
    ) -> (Option<&'a str>, ResponseCompletion) {
        use ResponseCompletion::{Error, Length, Stop};
        match status {
            Some("completed" | "queued" | "in_progress") => (status, Stop),
            Some("incomplete") => {
                let completion = match reason {
                    Some("max_output_tokens") => Length,
                    Some("content_filter") => Error("Codex response incomplete: content_filter"),
                    Some(_) => Error("Codex response incomplete: unrecognized provider reason"),
                    None => Error("Codex response incomplete without a provider reason"),
                };
                (status, completion)
            }
            Some("failed") => (status, Error("Codex response failed")),
            Some("cancelled") => (status, Error("Codex response cancelled")),
            _ => (None, Stop),
        }
    }

    /// Extract and subset-validate `response.usage`. Returns `Err` with a
    /// redaction-safe literal message when the reasoning-token subset
    /// invariant trips, so the caller can surface the safe validation detail
    /// without treating it as malformed upstream data.
    fn parse_response_usage(data: &RawResponseEvent) -> Result<Option<Usage>, String> {
        let Some(usage) = data
            .response
            .as_ref()
            .and_then(|response| response.usage.as_ref())
        else {
            return Ok(None);
        };
        let output = u64::from(usage.output_tokens.unwrap_or(0));
        if let Some(reasoning) = usage
            .output_tokens_details
            .as_ref()
            .and_then(|details| details.reasoning_tokens)
            && reasoning > output
        {
            return Err(format!(
                "reasoning_tokens ({reasoning}) exceeds output_tokens ({output})"
            ));
        }
        let cached = usage
            .input_tokens_details
            .as_ref()
            .and_then(|details| details.cached_tokens)
            .unwrap_or(0);
        let cache_write = usage
            .input_tokens_details
            .as_ref()
            .and_then(|details| details.cache_write_tokens)
            .unwrap_or(0);
        let total_tokens = usage.total_tokens;
        let reported = usage.input_tokens.is_some() && usage.output_tokens.is_some();
        let mut usage = Usage::reported(
            usage
                .input_tokens
                .unwrap_or(0)
                .saturating_sub(cached)
                .saturating_sub(cache_write),
            usage.output_tokens.unwrap_or(0),
            cached,
            cache_write,
            None,
            usage
                .output_tokens_details
                .as_ref()
                .and_then(|details| details.reasoning_tokens),
        );
        usage.reported = reported;
        usage.total_tokens = total_tokens;
        if let Some(tier) = parse_service_tier(data) {
            usage = usage.with_service_tier(tier);
        }
        Ok(Some(usage))
    }
}

fn sdk_error_summary(provider: &str, data: &RawResponseEvent) -> &'static str {
    let (code, message, kind) = match &data.error {
        Some(error) => (
            error.get("code"),
            error.get("message"),
            error.get("type").and_then(Value::as_str),
        ),
        None => (
            data.code.as_ref(),
            data.message.as_ref(),
            data.r#type.as_deref(),
        ),
    };
    if let Some(message) = message
        .and_then(Value::as_str)
        .filter(|message| !message.is_empty())
    {
        return stream_error_summary(provider, message);
    }
    // The SDK's message fallback is JSON. Restrict it to the scalar fields
    // that describe the error so unrelated payload fields cannot cause a retry.
    let code = code.filter(|code| code.is_string() || code.is_number());
    let diagnostic = serde_json::json!({ "code": code, "type": kind }).to_string();
    stream_error_summary(provider, &diagnostic)
}

/// Select the Codex error code for transport recovery and the redacted
/// diagnostic for the eventual public stream failure.
pub(crate) fn codex_stream_error<'a>(
    provider: &str,
    code: Option<&'a Value>,
    message: Option<&'a Value>,
    error: Option<&'a Value>,
) -> (Option<&'a str>, &'static str) {
    let field = |flat: Option<&'a Value>, key: &str| {
        flat.and_then(Value::as_str)
            .or_else(|| error?.get(key)?.as_str())
    };
    let code = field(code, "code");
    let detail = field(message, "message")
        .filter(|message| !message.is_empty())
        .or(code.filter(|code| !code.is_empty()));
    let summary = detail.map_or(OPENAI_RESPONSES_STREAM_ERROR, |detail| {
        stream_error_summary(provider, &format!("Codex error: {detail}"))
    });
    (code, summary)
}

fn failed_response_summary(provider: &str, codex: bool, error: Option<&Value>) -> &'static str {
    let Some(error) = error.filter(|error| error.is_object()) else {
        return OPENAI_RESPONSES_STREAM_ERROR;
    };
    let message = error["message"].as_str().unwrap_or_default();
    if codex {
        return stream_error_summary(provider, message);
    }
    let code = error["code"]
        .as_str()
        .filter(|code| !code.is_empty())
        .unwrap_or("unknown");
    stream_error_summary(provider, &format!("{code}: {message}"))
}

fn stream_error_summary(provider: &str, diagnostic: &str) -> &'static str {
    // Only locally defined summaries reach the cause, transcript and telemetry.
    match classify_whole_call_error(provider, diagnostic) {
        CallErrorClassification::ContextOverflow => {
            "openai responses stream error: context window exceeded"
        }
        CallErrorClassification::Quota => "openai responses stream error: quota exceeded",
        CallErrorClassification::Transient => {
            "openai responses stream error: upstream request failed"
        }
        CallErrorClassification::Terminal => OPENAI_RESPONSES_STREAM_ERROR,
    }
}

/// Parse the response-level service tier into its multiplier-bearing enum.
/// A present unknown value stays distinguishable from absence so it cannot
/// silently fall back to a requested discounted tier.
fn parse_service_tier(data: &RawResponseEvent) -> Option<crate::stream::ServiceTier> {
    use crate::stream::ServiceTier;
    match data
        .response
        .as_ref()
        .and_then(|response| response.service_tier.as_deref())
    {
        Some("auto") => Some(ServiceTier::Auto),
        Some("default") => Some(ServiceTier::Default),
        Some("flex") => Some(ServiceTier::Flex),
        Some("scale") => Some(ServiceTier::Scale),
        Some("priority") => Some(ServiceTier::Priority),
        Some("fast") => Some(ServiceTier::Fast),
        Some(_) => Some(ServiceTier::Unknown),
        None => None,
    }
}

struct ToolCallState {
    output_index: usize,
    content_index: usize,
    id: String,
    has_call_id: bool,
    item_id: String,
    name: String,
    arguments: String,
    draft: DraftText,
    ended: bool,
    /// Grammar custom-call state (task 20.11): the wrapping buffer for the
    /// raw wire input under its JSON property.
    custom_input: Option<GrammarInputBuffer>,
    decoded_draft: DraftText,
    decoded_field: Option<Arc<DecodedStringField>>,
}

/// One streaming reasoning item (task 20.37): a thinking block whose
/// signature finalizes at output_item.done.
struct ReasoningSlot {
    output_index: usize,
    content_index: usize,
}

/// Options for the shared Responses-family tool conversion (task 20.11,
/// V-34/AIR-040).
#[derive(Debug, Clone, Copy)]
pub(crate) struct ResponsesToolOptions {
    /// The wire-wide default strictness: `None` emits the provider's null
    /// strict (Codex), `Some(bool)` the configured default.
    pub default_strict: Option<bool>,
    /// Whether the wire supports per-tool strict mode at all.
    pub supports_strict_mode: bool,
    /// Whether the wire supports grammar custom tools.
    pub supports_grammar_tools: bool,
}

/// The compiled tool list plus the per-call grammar/strict facts the mapper
/// and diagnostics consume.
#[derive(Clone)]
pub(crate) struct ResponsesWireTools {
    pub tools: Vec<serde_json::Value>,
    /// Grammar tool name -> input property.
    pub grammar_input_properties: std::collections::HashMap<String, String>,
    /// Trusted declarations of strict-dispatched tools.
    pub strict_tools: Vec<crate::message::ToolDef>,
    /// Recorded constrained-sampling losses (grammar-target fallback).
    pub diagnostics: Vec<crate::stream::AssistantDiagnostic>,
}

/// Compile request-local tool metadata independently of wire placement.
/// Native additions remain inline; replay and response mapping still need
/// their grammar properties, strict wire-null normalization metadata and fallback diagnostics.
pub(crate) fn compile_projected_response_tools(
    messages: &[crate::message::Message],
    request_tools: &[crate::message::ToolDef],
    options: ResponsesToolOptions,
) -> Result<Option<ResponsesWireTools>, ProviderError> {
    let current_tools = crate::transcript::get_current_tools(messages);
    if current_tools.is_empty() {
        return Ok(None);
    }
    let mut wire = convert_responses_tools(&current_tools, options)?;
    if current_tools.as_slice() != request_tools {
        wire.tools = convert_responses_tools(request_tools, options)?.tools;
    }
    Ok(Some(wire))
}

/// Project registered tool declarations onto the Responses wire.
///
/// Grammar tools on a supporting wire project as `custom` tools with the
/// lark-preferred grammar format; on an unsupported target they fall back to
/// a plain JSON function tool with a recorded loss diagnostic. A supported
/// target without a usable variant or schema shape fails typed before
/// dispatch. `json_schema` tools resolve per-tool strict over the wire
/// default; require fails typed when strict mode is unavailable, and strict
/// parameters carry the converted private wire schema (the trusted
/// declaration is never modified).
pub(crate) fn convert_responses_tools(
    tools: &[crate::message::ToolDef],
    options: ResponsesToolOptions,
) -> Result<ResponsesWireTools, ProviderError> {
    use crate::constrained_sampling::{
        ConstrainedSampling, NoRejectedKeywords, make_strict_json_schema,
        resolve_grammar_constrained_sampling, resolve_json_schema_strict_sampling,
    };
    let fail = |detail: String| ProviderError::Config(ProviderErrorSummary::sanitized(detail));
    let mut wire_tools = Vec::with_capacity(tools.len());
    let mut grammar_input_properties = std::collections::HashMap::new();
    let mut strict_tools = Vec::new();
    let mut diagnostics = Vec::new();
    for tool in tools {
        let grammar = resolve_grammar_constrained_sampling(tool, options.supports_grammar_tools)
            .map_err(|error| fail(error.detail().to_owned()))?;
        if let Some(grammar) = grammar {
            grammar_input_properties.insert(tool.name.clone(), grammar.input_property.clone());
            wire_tools.push(serde_json::json!({
                "type": "custom",
                "name": tool.name,
                "description": tool.description,
                "format": {
                    "type": "grammar",
                    "syntax": grammar.format,
                    "definition": grammar.definition,
                },
            }));
            continue;
        }
        if matches!(
            &tool.constrained_sampling,
            Some(ConstrainedSampling::Grammar { .. })
        ) && !options.supports_grammar_tools
        {
            // Unsupported grammar target (V-34): plain JSON projection with
            // the loss recorded on the message.
            diagnostics.push(crate::stream::AssistantDiagnostic {
                kind: "constrained_sampling_fallback".into(),
                reason: "grammar_target_unsupported".into(),
                detail: Some(tool.name.clone()),
            });
        }
        let per_tool_strict = resolve_json_schema_strict_sampling(
            tool,
            options.supports_strict_mode,
            &NoRejectedKeywords,
        )
        .map_err(|error| fail(error.detail().to_owned()))?;
        let strict = per_tool_strict.or(options.default_strict);
        let parameters = if strict == Some(true) {
            let converted = make_strict_json_schema(&tool.input_schema, &NoRejectedKeywords)
                .map_err(|error| fail(error.detail().to_owned()))?;
            strict_tools.push(tool.clone());
            converted
        } else {
            tool.input_schema.clone()
        };
        let mut wire = serde_json::json!({
            "type": "function",
            "name": tool.name,
            "description": tool.description,
            "parameters": parameters,
        });
        if options.supports_strict_mode {
            wire["strict"] = match strict {
                Some(value) => serde_json::Value::Bool(value),
                None => serde_json::Value::Null,
            };
        }
        wire_tools.push(wire);
    }
    Ok(ResponsesWireTools {
        tools: wire_tools,
        grammar_input_properties,
        strict_tools,
        diagnostics,
    })
}

/// Dual-ID packing (task 20.11): `call_id|item_id` with the wire-type
/// prefix (`fc_` function calls, `ctc_` grammar custom calls); a
/// foreign-shaped item id is legalized through the prefix rather than
/// guessed.
fn dual_packed_id(call_id: &str, item_id: &str, prefix: &str) -> String {
    if item_id.is_empty() {
        return call_id.to_owned();
    }
    let mut item_id = item_id.to_owned();
    if !item_id.starts_with(prefix) {
        item_id = format!("{prefix}{item_id}");
    }
    format!("{call_id}|{item_id}")
}

/// Stateful conversion from Responses events to opi stream events.
pub(crate) struct ResponsesMapper {
    snapshot: crate::stream::ProducerSnapshot,
    partial: AssistantMessage,
    started: bool,
    pricing: Option<ModelPricing>,
    requested_service_tier: Option<crate::stream::ServiceTier>,
    pub(crate) saw_done: bool,
    defer_terminal: bool,
    pending_terminal: Option<StopReason>,
    text_content_index: Option<usize>,
    codex_text_slots: Vec<CodexTextSlot>,
    tool_calls: Vec<ToolCallState>,
    /// Live reasoning items (task 20.37), keyed by their wire id for
    /// terminal-output backfill.
    reasoning_slots: Vec<ReasoningSlot>,
    /// Grammar tools of this call (task 20.11): tool name -> input
    /// property.
    grammar_input_properties: std::collections::HashMap<String, String>,
    /// Strict-dispatched tools of this call: their returned arguments
    /// normalize nulls back onto the original trusted schema.
    strict_tools: std::collections::HashMap<String, crate::message::ToolDef>,
}

struct CodexTextSlot {
    output_index: usize,
    content_index: usize,
}

impl ResponsesMapper {
    pub(crate) fn take_start(&mut self) -> Option<AssistantStreamEvent> {
        (!std::mem::replace(&mut self.started, true)).then(|| AssistantStreamEvent::Start {
            partial: self.partial.clone(),
        })
    }

    pub(crate) fn decode_frame(&self, frame: &SseFrame) -> ParsedEvent {
        ResponsesEvent::decode(
            &frame.data,
            &frame.event,
            &self.partial.provider,
            self.partial.wire,
        )
    }

    pub(crate) fn decode_json(&self, data: &str) -> ParsedEvent {
        ResponsesEvent::decode(data, "", &self.partial.provider, self.partial.wire)
    }

    pub(crate) fn with_requested_service_tier(
        mut self,
        tier: Option<crate::stream::ServiceTier>,
    ) -> Self {
        self.requested_service_tier = tier;
        self
    }

    #[cfg(feature = "provider-openai-responses")]
    pub(crate) fn with_pricing(mut self, pricing: Option<ModelPricing>) -> Self {
        self.pricing = pricing;
        self
    }

    /// Hold a successful terminal until the provider source reaches EOF.
    ///
    /// Pi invokes the provider observer for every item yielded by the source,
    /// including items after `response.completed`. The HTTP adapters use this
    /// mode so a tail observer failure cannot be hidden behind an already
    /// published Done event.
    pub(crate) fn with_deferred_terminal(mut self) -> Self {
        self.defer_terminal = true;
        self
    }

    pub(crate) fn has_pending_terminal(&self) -> bool {
        self.pending_terminal.is_some()
    }

    /// Publish the single deferred Done after the source has reached EOF.
    pub(crate) fn flush_pending_terminal(
        &mut self,
    ) -> Vec<Result<AssistantStreamEvent, ProviderError>> {
        if self.saw_done {
            return Vec::new();
        }
        let Some(reason) = self.pending_terminal.take() else {
            return Vec::new();
        };
        self.saw_done = true;
        vec![Ok(AssistantStreamEvent::Done {
            reason,
            message: self.partial.clone(),
        })]
    }

    fn record_usage(&mut self, mut usage: Usage) {
        use crate::stream::ServiceTier;
        usage.effective_service_tier = match self.partial.wire {
            Some(WireApi::OpenAiCodexResponses)
                if usage.service_tier == Some(ServiceTier::Default)
                    && matches!(
                        self.requested_service_tier,
                        Some(ServiceTier::Flex | ServiceTier::Priority)
                    ) =>
            {
                self.requested_service_tier
            }
            Some(WireApi::OpenAiResponses | WireApi::OpenAiCodexResponses) => {
                usage.service_tier.or(self.requested_service_tier)
            }
            _ => None,
        };
        if let Some(pricing) = &self.pricing
            && let Some(wire) = self.partial.wire
            && let Some(cost) = calculate_cost_tiered(&usage, pricing, &self.partial.model, wire)
        {
            usage.cost = cost;
        }
        self.partial.usage = usage;
    }

    /// The mapper's current partial assistant message (task 20.16): the
    /// WebSocket continuation publishes from the same accumulated state the
    /// public stream observed.
    pub(crate) fn partial(&self) -> &crate::message::AssistantMessage {
        &self.partial
    }

    pub(crate) fn set_snapshot(&mut self, snapshot: crate::stream::ProducerSnapshot) {
        self.snapshot = snapshot;
        self.snapshot.record(&self.partial);
    }

    /// Record the grammar custom-tool map of this call (task 20.11).
    pub(crate) fn set_grammar_tools(
        &mut self,
        properties: std::collections::HashMap<String, String>,
    ) {
        self.grammar_input_properties = properties;
    }

    /// Record the strict-dispatched tool declarations of this call.
    pub(crate) fn set_strict_tools(&mut self, tools: Vec<crate::message::ToolDef>) {
        self.strict_tools = tools
            .into_iter()
            .map(|tool| (tool.name.clone(), tool))
            .collect();
    }

    /// Record the wire-native effort this reply runs under (task 20.37):
    /// stamped only when the wire replays thinking levels as
    /// configuration_update items.
    pub(crate) fn set_provider_thinking_level(&mut self, level: Option<String>) {
        self.partial.provider_thinking_level = level;
        self.snapshot.record(&self.partial);
    }

    /// Seed message-level constrained-sampling diagnostics (task 20.11):
    /// recorded grammar-target fallback losses ride the message.
    pub(crate) fn seed_diagnostics(
        &mut self,
        diagnostics: Vec<crate::stream::AssistantDiagnostic>,
    ) {
        self.partial.diagnostics.extend(diagnostics);
    }

    pub(crate) fn process(
        &mut self,
        event: ResponsesEvent,
    ) -> Vec<Result<AssistantStreamEvent, ProviderError>> {
        let events = self.process_inner(event);
        if events.iter().any(Result::is_err) {
            self.saw_done = true;
        }
        if let [Ok(AssistantStreamEvent::ToolCallDelta { partial, .. })] = events.as_slice() {
            self.snapshot.record_partial(partial.clone());
        } else {
            self.snapshot.record(&self.partial);
        }
        events
    }

    pub(crate) fn failure(&self, cause: ProviderError) -> ProviderError {
        self.snapshot
            .failure(cause.with_partial(self.partial.clone()))
    }

    /// Carry the terminal's wire status on this attempt's partial result.
    pub(crate) fn stream_failure(
        &mut self,
        raw_stop_reason: Option<String>,
        summary: &'static str,
    ) -> ProviderError {
        self.partial.raw_stop_reason = raw_stop_reason;
        self.failure(ProviderError::StreamError(
            ProviderErrorSummary::attested_static(summary),
        ))
    }

    pub(crate) fn new(provider: &str, wire: WireApi, model: &str) -> Self {
        Self {
            snapshot: crate::stream::ProducerSnapshot::default(),
            partial: empty_assistant_message(provider, wire, model),
            pricing: None,
            requested_service_tier: None,
            saw_done: false,
            defer_terminal: false,
            pending_terminal: None,
            started: false,
            text_content_index: None,
            codex_text_slots: Vec::new(),
            tool_calls: Vec::new(),
            reasoning_slots: Vec::new(),
            grammar_input_properties: std::collections::HashMap::new(),
            strict_tools: std::collections::HashMap::new(),
        }
    }

    fn process_inner(
        &mut self,
        event: ResponsesEvent,
    ) -> Vec<Result<AssistantStreamEvent, ProviderError>> {
        if self.saw_done {
            return Vec::new();
        }
        if self.pending_terminal.is_some()
            && !matches!(
                event,
                ResponsesEvent::Completed { .. } | ResponsesEvent::Error { .. }
            )
        {
            return Vec::new();
        }
        let codex = self.partial.wire == Some(WireApi::OpenAiCodexResponses);
        match event {
            ResponsesEvent::Created { model, id } => {
                // Reported model is a separate fact from the requested
                // identity set at construction (AIR-010/RP-02).
                if let Some(model) = model {
                    self.partial.response_model = Some(model);
                }
                if let Some(id) = id {
                    self.partial.response_id = Some(id);
                }
                self.take_start().map(Ok).into_iter().collect()
            }
            ResponsesEvent::OutputItemAdded { output_index, item } => {
                if codex && item.item_type == "message" {
                    return self
                        .start_codex_text(output_index)
                        .1
                        .map(Ok)
                        .into_iter()
                        .collect();
                }
                if item.item_type == "reasoning" {
                    // Reasoning item (task 20.37): a thinking block whose
                    // signature (the serialized wire item) is finalized at
                    // output_item.done.
                    let mut events: Vec<Result<AssistantStreamEvent, ProviderError>> =
                        self.end_text().into_iter().map(Ok).collect();
                    let content_index = self.partial.content.len();
                    self.partial.content.push(AssistantContent::Thinking {
                        thinking: String::new(),
                        signature: None,
                    });
                    self.reasoning_slots.push(ReasoningSlot {
                        output_index,
                        content_index,
                    });
                    events.push(Ok(AssistantStreamEvent::ThinkingStart {
                        content_index,
                        partial: self.partial.clone(),
                    }));
                    return events;
                }
                if item.item_type == "custom_tool_call" {
                    // Grammar custom call (task 20.11): a tool-call slot whose
                    // raw wire input wraps into incremental JSON under the
                    // tool's input property.
                    let mut events: Vec<Result<AssistantStreamEvent, ProviderError>> =
                        self.end_text().into_iter().map(Ok).collect();
                    let id = item.call_id.clone().unwrap_or_default();
                    let name = item.name.clone().unwrap_or_default();
                    let property = self
                        .grammar_input_properties
                        .get(&name)
                        .cloned()
                        .unwrap_or_else(|| "input".to_owned());
                    let input = item.input.unwrap_or_default();
                    let arguments = serde_json::json!({ &property: &input }).to_string();
                    let content_index = self.partial.content.len();
                    self.partial.content.push(AssistantContent::ToolCall {
                        tool_call: ToolCall {
                            id: id.clone(),
                            name: name.clone(),
                            arguments: arguments.clone(),
                            namespace: None,
                            arguments_error: None,
                            signature: None,
                        },
                    });
                    self.tool_calls.push(ToolCallState {
                        output_index,
                        content_index,
                        has_call_id: !id.is_empty(),
                        id,
                        item_id: item.id.clone().unwrap_or_default(),
                        name,
                        arguments,
                        draft: Default::default(),
                        ended: false,
                        custom_input: Some(GrammarInputBuffer::new(property, input)),
                        decoded_draft: DraftText::default(),
                        decoded_field: None,
                    });
                    events.push(Ok(AssistantStreamEvent::ToolCallStart {
                        content_index,
                        partial: self.partial.clone(),
                    }));
                    return events;
                }
                if item.item_type != "function_call" {
                    return Vec::new();
                }
                let mut events: Vec<Result<AssistantStreamEvent, ProviderError>> =
                    self.end_text().into_iter().map(Ok).collect();
                let item_id = item.id.clone().unwrap_or_default();
                let call_id = item.call_id.filter(|call_id| !call_id.is_empty());
                let has_call_id = call_id.is_some();
                let id = call_id.unwrap_or_else(|| item_id.clone());
                let name = item.name.unwrap_or_default();
                let arguments = item.arguments.unwrap_or_default();
                let content_index = self.partial.content.len();
                self.partial.content.push(AssistantContent::ToolCall {
                    tool_call: ToolCall {
                        id: id.clone(),
                        name: name.clone(),
                        arguments: arguments.clone(),
                        namespace: None,
                        arguments_error: None,
                        signature: None,
                    },
                });
                self.tool_calls.push(ToolCallState {
                    output_index,
                    item_id,
                    content_index,
                    id,
                    has_call_id,
                    name,
                    arguments,
                    draft: Default::default(),
                    ended: false,
                    custom_input: None,
                    decoded_draft: DraftText::default(),
                    decoded_field: None,
                });
                events.push(Ok(AssistantStreamEvent::ToolCallStart {
                    content_index,
                    partial: self.partial.clone(),
                }));
                events
            }
            ResponsesEvent::ContentPartAdded
            | ResponsesEvent::TextDone
            | ResponsesEvent::Ignore => Vec::new(),
            ResponsesEvent::TextDelta {
                output_index,
                delta,
            } => {
                let mut events = Vec::new();
                let content_index = if codex {
                    // Older peers may send a text delta before the item is announced.
                    let (index, start) = self.start_codex_text(output_index);
                    events.extend(start.map(Ok));
                    index
                } else if let Some(index) = self.text_content_index {
                    index
                } else {
                    if delta.is_empty() {
                        return events;
                    }
                    let (content_index, start) = self.start_text();
                    self.text_content_index = Some(content_index);
                    events.push(Ok(start));
                    content_index
                };
                if let Some(AssistantContent::Text { text, .. }) =
                    self.partial.content.get_mut(content_index)
                {
                    text.push_str(&delta);
                }
                events.push(Ok(AssistantStreamEvent::TextDelta {
                    content_index,
                    delta,
                    partial: self.partial.clone(),
                }));
                events
            }
            ResponsesEvent::CodexTextDone {
                output_index,
                id,
                phase,
                text,
            } => self
                .finish_codex_text(output_index, id, phase, text)
                .into_iter()
                .map(Ok)
                .collect(),
            ResponsesEvent::FunctionCallDelta {
                output_index,
                delta,
            } => {
                if delta.is_empty() {
                    return Vec::new();
                }
                let multiple = self.tool_calls.len() > 1;
                let Some(state) = self.tool_calls.iter_mut().find(|state| {
                    state.output_index == output_index
                        && !state.ended
                        && state.custom_input.is_none()
                }) else {
                    return Vec::new();
                };
                state.arguments.push_str(&delta);
                let content_index = state.content_index;
                if let Some(AssistantContent::ToolCall { tool_call }) =
                    self.partial.content.get_mut(content_index)
                {
                    tool_call.arguments.push_str(&delta);
                }
                let partial = if multiple {
                    if state.draft.len() + delta.len() == state.arguments.len() {
                        state.draft.append(&delta);
                    }
                    self.tool_delta_partial()
                } else {
                    ToolCallDeltaPartial::from_append(
                        &mut self.partial,
                        content_index,
                        &mut state.draft,
                        &delta,
                    )
                };
                vec![Ok(AssistantStreamEvent::ToolCallDelta {
                    content_index,
                    partial,
                    delta,
                })]
            }
            ResponsesEvent::FunctionCallArgumentsDone {
                output_index,
                arguments,
            } => {
                let Some(state) = self.tool_calls.iter_mut().find(|state| {
                    state.output_index == output_index
                        && !state.ended
                        && state.custom_input.is_none()
                }) else {
                    return Vec::new();
                };
                if let Some(suffix) = arguments.strip_prefix(&state.arguments) {
                    let delta = suffix.to_owned();
                    return self.process_inner(ResponsesEvent::FunctionCallDelta {
                        output_index,
                        delta,
                    });
                }
                state.arguments = arguments;
                state.draft = Default::default();
                if let Some(AssistantContent::ToolCall { tool_call }) =
                    self.partial.content.get_mut(state.content_index)
                {
                    tool_call.arguments.clone_from(&state.arguments);
                }
                Vec::new()
            }
            ResponsesEvent::ReasoningSummaryTextDelta {
                output_index,
                delta,
            }
            | ResponsesEvent::ReasoningTextDelta {
                output_index,
                delta,
            } => {
                if delta.is_empty() {
                    return Vec::new();
                }
                self.push_thinking_delta(output_index, &delta)
            }
            ResponsesEvent::ReasoningSummaryPartDone { output_index } => {
                self.push_thinking_delta(output_index, "\n\n")
            }
            ResponsesEvent::CustomToolCallInputDelta {
                output_index,
                delta,
            } => match self.append_custom_input(output_index, &delta, false) {
                Ok(Some(wrapped_delta)) => {
                    let Some(content_index) = self
                        .tool_calls
                        .iter()
                        .find(|state| state.output_index == output_index)
                        .map(|state| state.content_index)
                    else {
                        return Vec::new();
                    };
                    vec![Ok(AssistantStreamEvent::ToolCallDelta {
                        content_index,
                        delta: wrapped_delta,
                        partial: self.tool_delta_partial(),
                    })]
                }
                Ok(None) => Vec::new(),
                Err(error) => vec![Err(self.failure(error))],
            },
            ResponsesEvent::CustomToolCallInputDone {
                output_index,
                input,
            } => match self.append_custom_input(output_index, &input, true) {
                Ok(Some(wrapped_delta)) => {
                    let Some(content_index) = self
                        .tool_calls
                        .iter()
                        .find(|state| state.output_index == output_index)
                        .map(|state| state.content_index)
                    else {
                        return Vec::new();
                    };
                    vec![Ok(AssistantStreamEvent::ToolCallDelta {
                        content_index,
                        delta: wrapped_delta,
                        partial: self.tool_delta_partial(),
                    })]
                }
                Ok(None) => Vec::new(),
                Err(error) => vec![Err(self.failure(error))],
            },
            ResponsesEvent::OutputItemDone { output_index, item } => {
                if item.item_type == "reasoning" {
                    return self
                        .finish_reasoning(output_index, &item)
                        .into_iter()
                        .map(Ok)
                        .collect();
                }
                if matches!(
                    item.item_type.as_str(),
                    "function_call" | "custom_tool_call"
                ) && self.tool_calls.iter().any(|state| {
                    state.output_index == output_index
                        && (state.ended
                            || state.custom_input.is_some()
                                != (item.item_type == "custom_tool_call"))
                }) {
                    return Vec::new();
                }
                if item.item_type == "custom_tool_call" {
                    let mut events = if self
                        .tool_calls
                        .iter()
                        .all(|state| state.output_index != output_index)
                    {
                        self.process_inner(ResponsesEvent::OutputItemAdded {
                            output_index,
                            item: item.clone(),
                        })
                    } else {
                        Vec::new()
                    };
                    self.update_tool_call(output_index, &item);
                    let input = item.input.clone().unwrap_or_else(|| {
                        self.tool_calls
                            .iter()
                            .find(|state| state.output_index == output_index)
                            .and_then(|state| state.custom_input.as_ref())
                            .map(|custom| custom.input().to_owned())
                            .unwrap_or_default()
                    });
                    match self.append_custom_input(output_index, &input, true) {
                        Ok(Some(delta)) => {
                            if let Some(state) = self
                                .tool_calls
                                .iter()
                                .find(|state| state.output_index == output_index)
                            {
                                events.push(Ok(AssistantStreamEvent::ToolCallDelta {
                                    content_index: state.content_index,
                                    delta,
                                    partial: self.tool_delta_partial(),
                                }));
                            }
                        }
                        Ok(None) => {}
                        Err(error) => {
                            events.push(Err(self.failure(error)));
                            return events;
                        }
                    }
                    events.extend(self.finish_tool_call(output_index).map(Ok));
                    return events;
                }
                if item.item_type != "function_call" {
                    return Vec::new();
                }
                let mut events = if self
                    .tool_calls
                    .iter()
                    .all(|state| state.output_index != output_index)
                {
                    self.process_inner(ResponsesEvent::OutputItemAdded {
                        output_index,
                        item: item.clone(),
                    })
                } else {
                    Vec::new()
                };
                self.update_tool_call(output_index, &item);
                events.extend(self.finish_tool_call(output_index).map(Ok));
                events
            }
            ResponsesEvent::Completed {
                usage,
                raw_stop_reason,
                completion,
                end_turn,
                model,
                id,
                output,
            } => {
                self.partial.raw_stop_reason = raw_stop_reason;
                // On the Responses wire a failed terminal leaves open blocks
                // in the partial. Codex retains its existing display tail.
                let close_blocks = !matches!(completion, ResponseCompletion::Error(_)) || codex;
                let mut events: Vec<Result<AssistantStreamEvent, ProviderError>> = Vec::new();
                if close_blocks {
                    events.extend(self.end_text().into_iter().map(Ok));
                    for slot in std::mem::take(&mut self.codex_text_slots) {
                        events.extend(self.text_end_at(slot.content_index).map(Ok));
                    }
                }
                // Terminal-output backfill (task 20.37) before Done: patch
                // reasoning signatures the per-item frames omitted.
                self.backfill_reasoning_signatures(&output);
                match completion {
                    ResponseCompletion::Stop => {
                        for (output_index, item) in output.iter().enumerate() {
                            if item.item_type == "custom_tool_call" && item.input.is_some() {
                                events.extend(self.process_inner(ResponsesEvent::OutputItemDone {
                                    output_index,
                                    item: item.clone(),
                                }));
                            } else if item.item_type == "function_call"
                                && matches!(item.status.as_deref(), None | Some("completed"))
                                && item
                                    .arguments
                                    .as_ref()
                                    .is_some_and(|arguments| !arguments.is_empty())
                                && self.tool_calls.iter().any(|state| {
                                    !state.ended
                                        && state.custom_input.is_none()
                                        && state.output_index == output_index
                                        && item.call_id.as_deref() == Some(state.id.as_str())
                                        && item.id.as_deref() == Some(state.item_id.as_str())
                                        && item.name.as_deref() == Some(state.name.as_str())
                                })
                            {
                                // Some compatible servers provide the complete
                                // final item only in the terminal output array.
                                self.update_tool_call(output_index, item);
                                events.extend(self.finish_tool_call(output_index).map(Ok));
                            }
                        }
                        if events.iter().any(Result::is_err) {
                            return events;
                        }
                    }
                    ResponseCompletion::Length | ResponseCompletion::Error(_) if close_blocks => {
                        events.extend(self.end_thinking_all().into_iter().map(Ok));
                    }
                    _ => {}
                }
                if let Some(model) = model {
                    self.partial.response_model = Some(model);
                }
                if let Some(id) = id {
                    self.partial.response_id = Some(id);
                }
                if let Some(usage) = usage {
                    self.record_usage(usage);
                }
                if matches!(completion, ResponseCompletion::Stop)
                    && self.tool_calls.iter().any(|state| !state.ended)
                {
                    self.saw_done = true;
                    events.push(Err(self.failure(ProviderError::StreamError(
                        ProviderErrorSummary::attested_static(
                            "Responses completed with an unfinished tool call",
                        ),
                    ))));
                    return events;
                }
                if let Some(end_turn) = end_turn {
                    self.partial.diagnostics.push(AssistantDiagnostic {
                        kind: CODEX_END_TURN_DIAGNOSTIC.into(),
                        reason: end_turn.to_string(),
                        detail: None,
                    });
                }
                let reason = match completion {
                    ResponseCompletion::Stop
                        if self.partial.content.iter().any(|content| {
                            matches!(content, AssistantContent::ToolCall { .. })
                        }) =>
                    {
                        StopReason::ToolUse
                    }
                    ResponseCompletion::Stop => StopReason::Stop,
                    ResponseCompletion::Length => {
                        // A truncated call is still part of the next request's
                        // history. Keep both wire IDs without closing the block
                        // or treating its argument prefix as final.
                        for state in self.tool_calls.iter().filter(|state| !state.ended) {
                            if let Some(AssistantContent::ToolCall { tool_call }) =
                                self.partial.content.get_mut(state.content_index)
                            {
                                let prefix = if state.custom_input.is_some() {
                                    "ctc_"
                                } else {
                                    "fc_"
                                };
                                tool_call.id = dual_packed_id(&state.id, &state.item_id, prefix);
                            }
                        }
                        StopReason::Length
                    }
                    ResponseCompletion::Error(summary) => {
                        self.saw_done = true;
                        events.push(Err(self.failure(ProviderError::StreamError(
                            ProviderErrorSummary::attested_static(summary),
                        ))));
                        return events;
                    }
                };
                self.partial.stop_reason = reason;
                if self.defer_terminal {
                    self.pending_terminal = Some(reason);
                    return events;
                }
                self.saw_done = true;
                events.push(Ok(AssistantStreamEvent::Done {
                    reason,
                    message: self.partial.clone(),
                }));
                events
            }
            ResponsesEvent::Error {
                raw_stop_reason,
                summary,
            } => {
                self.saw_done = true;
                vec![Err(self.stream_failure(raw_stop_reason, summary))]
            }
        }
    }

    fn start_text(&mut self) -> (usize, AssistantStreamEvent) {
        let content_index = self.partial.content.len();
        self.partial.content.push(AssistantContent::Text {
            text: String::new(),
            signature: None,
        });
        (
            content_index,
            AssistantStreamEvent::TextStart {
                content_index,
                partial: self.partial.clone(),
            },
        )
    }

    fn start_codex_text(&mut self, output_index: usize) -> (usize, Option<AssistantStreamEvent>) {
        if let Some(slot) = self
            .codex_text_slots
            .iter()
            .find(|slot| slot.output_index == output_index)
        {
            return (slot.content_index, None);
        }
        let (content_index, start) = self.start_text();
        self.codex_text_slots.push(CodexTextSlot {
            output_index,
            content_index,
        });
        (content_index, Some(start))
    }

    fn finish_codex_text(
        &mut self,
        output_index: usize,
        id: Option<String>,
        phase: Option<String>,
        finalized_text: Option<String>,
    ) -> Vec<AssistantStreamEvent> {
        let (content_index, start) = self.start_codex_text(output_index);
        self.codex_text_slots
            .retain(|slot| slot.output_index != output_index);
        if let Some(AssistantContent::Text { text, signature }) =
            self.partial.content.get_mut(content_index)
        {
            if let Some(finalized) = finalized_text {
                *text = finalized;
            }
            *signature = id.map(|id| {
                let mut value = serde_json::json!({"v":1,"id":id});
                if let Some(phase) = phase {
                    value["phase"] = serde_json::json!(phase);
                }
                value.to_string()
            });
        }
        start
            .into_iter()
            .chain(self.text_end_at(content_index))
            .collect()
    }

    fn end_text(&mut self) -> Vec<AssistantStreamEvent> {
        self.text_content_index
            .take()
            .and_then(|index| self.text_end_at(index))
            .into_iter()
            .collect()
    }

    fn text_end_at(&self, content_index: usize) -> Option<AssistantStreamEvent> {
        match self.partial.content.get(content_index) {
            Some(AssistantContent::Text { text, .. }) => Some(AssistantStreamEvent::TextEnd {
                content_index,
                content: text.clone(),
                partial: self.partial.clone(),
            }),
            _ => None,
        }
    }

    /// Append one reasoning increment to the matching live thinking block
    /// (task 20.37) and publish the delta.
    fn push_thinking_delta(
        &mut self,
        output_index: usize,
        delta: &str,
    ) -> Vec<Result<AssistantStreamEvent, ProviderError>> {
        let Some(slot) = self
            .reasoning_slots
            .iter()
            .find(|slot| slot.output_index == output_index)
        else {
            return Vec::new();
        };
        let content_index = slot.content_index;
        if let Some(AssistantContent::Thinking { thinking, .. }) =
            self.partial.content.get_mut(content_index)
        {
            thinking.push_str(delta);
        }
        vec![Ok(AssistantStreamEvent::ThinkingDelta {
            content_index,
            delta: delta.to_owned(),
            partial: self.partial.clone(),
        })]
    }

    /// Finalize one reasoning item (task 20.37): the block's text prefers
    /// the item's summary/content over the streamed deltas, and the block
    /// persists the serialized wire item as its replay signature.
    fn finish_reasoning(
        &mut self,
        output_index: usize,
        item: &RawOutputItemOwned,
    ) -> Vec<AssistantStreamEvent> {
        let Some(position) = self
            .reasoning_slots
            .iter()
            .position(|slot| slot.output_index == output_index)
        else {
            return Vec::new();
        };
        let slot = self.reasoning_slots.remove(position);
        let signature = item.reasoning_signature.clone();
        let finalized_text = reasoning_item_text(signature.as_deref());
        let Some(AssistantContent::Thinking {
            thinking,
            signature: target,
        }) = self.partial.content.get_mut(slot.content_index)
        else {
            return Vec::new();
        };
        // Source order: the item's summary, then its raw content, then the
        // streamed deltas already accumulated.
        if !finalized_text.is_empty() {
            *thinking = finalized_text;
        }
        *target = signature;
        let content = thinking.clone();
        vec![AssistantStreamEvent::ThinkingEnd {
            content_index: slot.content_index,
            content,
            partial: self.partial.clone(),
        }]
    }

    /// Close the live thinking slot without a terminal item (EOF safety):
    /// publishes the accumulated text without a signature.
    fn end_thinking_all(&mut self) -> Vec<AssistantStreamEvent> {
        let mut events = Vec::new();
        while !self.reasoning_slots.is_empty() {
            let slot = self.reasoning_slots.remove(0);
            let content = match self.partial.content.get(slot.content_index) {
                Some(AssistantContent::Thinking { thinking, .. }) => thinking.clone(),
                _ => continue,
            };
            events.push(AssistantStreamEvent::ThinkingEnd {
                content_index: slot.content_index,
                content,
                partial: self.partial.clone(),
            });
        }
        events
    }

    /// Backfill reasoning signatures from the terminal response output
    /// (task 20.37): some servers (Azure) omit `encrypted_content` from
    /// output_item.done and provide it only on response.completed; patch
    /// matching finalized blocks (signatures embed the item id) so
    /// store:false replay stays stateless.
    fn backfill_reasoning_signatures(&mut self, output: &[RawOutputItemOwned]) {
        for item in output {
            if item.item_type != "reasoning" {
                continue;
            }
            let (Some(item_id), Some(encrypted)) =
                (item.id.as_deref(), item.encrypted_content.as_deref())
            else {
                continue;
            };
            for content in &mut self.partial.content {
                let AssistantContent::Thinking { signature, .. } = content else {
                    continue;
                };
                let Some(sig) = signature.clone() else {
                    continue;
                };
                let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&sig) else {
                    continue;
                };
                if value.get("id").and_then(serde_json::Value::as_str) == Some(item_id)
                    && value.get("encrypted_content").is_none()
                {
                    value["encrypted_content"] = serde_json::json!(encrypted);
                    *signature = Some(value.to_string());
                }
            }
        }
    }

    fn finish_tool_call(&mut self, output_index: usize) -> Option<AssistantStreamEvent> {
        let state = self
            .tool_calls
            .iter_mut()
            .find(|state| state.output_index == output_index)?;
        if state.ended {
            return None;
        }
        state.ended = true;
        state.draft = Default::default();
        let content_index = state.content_index;
        // Grammar custom calls (task 20.11): the authoritative arguments are
        // the raw input under its property (already maintained per delta);
        // textual finalization and its error fact do not apply.
        if state.custom_input.is_some() {
            let arguments = state.arguments.clone();
            let item_id = state.item_id.clone();
            let id = state.id.clone();
            let name = state.name.clone();
            let tool_call = ToolCall {
                id: dual_packed_id(&id, &item_id, "ctc_"),
                name,
                arguments: arguments.clone(),
                namespace: None,
                arguments_error: None,
                signature: None,
            };
            if let Some(AssistantContent::ToolCall { tool_call: partial }) =
                self.partial.content.get_mut(content_index)
            {
                partial.arguments = arguments;
                partial.id = tool_call.id.clone();
            }
            return Some(AssistantStreamEvent::ToolCallEnd {
                content_index,
                tool_call,
                partial: self.partial.clone(),
            });
        }
        // Final textual arguments are parsed once at item end (AIR-048).
        let (mut arguments, arguments_error) =
            ToolCall::finalize_text_arguments(state.arguments.clone());
        // Strict-dispatched tools (task 20.11): normalize explicit nulls
        // back onto the original trusted schema.
        if arguments_error.is_none()
            && let Some(tool) = self.strict_tools.get(&state.name)
            && let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&arguments)
        {
            let mut normalized = parsed;
            crate::constrained_sampling::normalize_wire_arguments_nulls(
                &tool.input_schema,
                &mut normalized,
            );
            arguments = serde_json::to_string(&normalized).unwrap_or(arguments);
        }
        // The canonical id carries `call_id|item_id` so same-identity replay
        // can restore both fields. Item ids must start with `fc_`; a
        // foreign-shaped one is legalized through a stable digest instead
        // of being guessed (RP-02/RP-07).
        let item_id = state.item_id.clone();
        let id = state.id.clone();
        let packed_id = dual_packed_id(&id, &item_id, "fc_");
        let tool_call = ToolCall {
            id: packed_id,
            name: state.name.clone(),
            arguments: arguments.clone(),
            namespace: None,
            arguments_error,
            signature: None,
        };
        if let Some(AssistantContent::ToolCall { tool_call: partial }) =
            self.partial.content.get_mut(content_index)
        {
            partial.arguments = arguments;
            partial.arguments_error = tool_call.arguments_error.clone();
            // The finalized message carries the packed dual id so the
            // canonical history round-trips both parts (V-07).
            partial.id = tool_call.id.clone();
        }
        Some(AssistantStreamEvent::ToolCallEnd {
            content_index,
            tool_call,
            partial: self.partial.clone(),
        })
    }

    fn tool_delta_partial(&mut self) -> ToolCallDeltaPartial {
        let drafts = self.tool_calls.iter_mut().map(|state| {
            let suffix = if state
                .custom_input
                .as_ref()
                .is_some_and(|input| !input.is_closed())
            {
                GRAMMAR_INPUT_END
            } else {
                ""
            };
            (
                state.content_index,
                &mut state.draft,
                suffix,
                state.decoded_field.clone(),
            )
        });
        ToolCallDeltaPartial::from_drafts(&mut self.partial, drafts)
    }

    /// A delta carries a raw fragment. A close supplies the complete value
    /// and must agree with the input already released to observers.
    fn append_custom_input(
        &mut self,
        output_index: usize,
        input: &str,
        close: bool,
    ) -> Result<Option<String>, ProviderError> {
        let Some(state) = self
            .tool_calls
            .iter_mut()
            .find(|state| state.output_index == output_index)
        else {
            return Ok(None);
        };
        let Some(custom) = state.custom_input.as_mut() else {
            return Ok(None);
        };
        let started = custom.is_started();
        let wrapped = if close {
            append_grammar_tool_input_delta(custom, input, true)
        } else {
            custom.append_fragment(input, false)
        }
        .map_err(|error| {
            ProviderError::StreamError(ProviderErrorSummary::sanitized(error.detail()))
        })?;
        let Some(delta) = &wrapped else {
            return Ok(None);
        };
        // The wrapper and decoded text come from the same monotonic update.
        // Keep both event-time prefixes so a transform can use either view.
        let decoded = &mut state.decoded_draft;
        decoded.append(&custom.input()[decoded.len()..]);
        state.decoded_field = Some(Arc::new(DecodedStringField {
            key: custom.input_property().to_owned(),
            value: decoded.prefix(),
        }));
        let AssistantContent::ToolCall { tool_call } =
            &mut self.partial.content[state.content_index]
        else {
            unreachable!("custom input belongs to a tool block");
        };
        // Keep materialized snapshots valid JSON, including during an open
        // input. The shared draft stores the append-only part of that JSON.
        for arguments in [&mut state.arguments, &mut tool_call.arguments] {
            if started {
                arguments.truncate(arguments.len() - GRAMMAR_INPUT_END.len());
            } else {
                arguments.clear();
            }
            arguments.push_str(delta);
            if !close {
                arguments.push_str(GRAMMAR_INPUT_END);
            }
        }
        if started
            && state.draft.len() + delta.len()
                == state.arguments.len() - if close { 0 } else { GRAMMAR_INPUT_END.len() }
        {
            state.draft.append(delta);
        } else {
            state.draft = Default::default();
        }
        Ok(wrapped)
    }

    fn update_tool_call(&mut self, output_index: usize, item: &RawOutputItemOwned) {
        let Some(state) = self
            .tool_calls
            .iter_mut()
            .find(|state| state.output_index == output_index && !state.ended)
        else {
            return;
        };
        // A function call's populated identity belongs to its indexed start
        // frame. Closing frames can supply previously absent fields.
        let grammar = state.custom_input.is_some();
        if (grammar || !state.has_call_id)
            && let Some(call_id) = item.call_id.as_ref()
            && !call_id.is_empty()
        {
            state.id = call_id.clone();
            state.has_call_id = true;
        } else if let Some(id) = item.id.as_ref()
            && state.id.is_empty()
        {
            state.id = id.clone();
        }
        if (grammar || state.item_id.is_empty())
            && let Some(item_id) = item.id.as_ref()
            && !item_id.is_empty()
        {
            state.item_id = item_id.clone();
        }
        if (grammar || state.name.is_empty())
            && let Some(name) = item.name.as_ref()
            && !name.is_empty()
        {
            state.name = name.clone();
        }
        if !grammar
            && let Some(arguments) = item
                .arguments
                .as_ref()
                .filter(|arguments| !arguments.is_empty())
        {
            state.arguments = arguments.clone();
            state.draft = Default::default();
        }
        if let Some(AssistantContent::ToolCall { tool_call }) =
            self.partial.content.get_mut(state.content_index)
        {
            tool_call.id = state.id.clone();
            tool_call.name = state.name.clone();
            tool_call.arguments = state.arguments.clone();
        }
    }
}

fn empty_assistant_message(provider: &str, wire: WireApi, model: &str) -> AssistantMessage {
    AssistantMessage {
        projection: None,
        content: Vec::new(),
        api: crate::ApiKind::OpenAi,
        provider: provider.into(),
        model: model.to_owned(),
        response_model: None,
        wire: Some(wire),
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

/// Prefer the reasoning item's summary text, then its raw content text,
/// from a persisted reasoning signature; empty when neither is present.
fn reasoning_item_text(signature: Option<&str>) -> String {
    let Some(signature) = signature else {
        return String::new();
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(signature) else {
        return String::new();
    };
    let join_parts = |key: &str| -> String {
        value
            .get(key)
            .and_then(serde_json::Value::as_array)
            .map(|parts| {
                parts
                    .iter()
                    .filter_map(|part| part.get("text").and_then(serde_json::Value::as_str))
                    .collect::<Vec<_>>()
                    .join("\n\n")
            })
            .unwrap_or_default()
    };
    let summary = join_parts("summary");
    if !summary.is_empty() {
        return summary;
    }
    join_parts("content")
}

/// Split a packed dual Responses tool-call id (`call_id|fc_item_id`) into
/// its call and item parts; ids without a separator carry only a call id.
fn split_packed_call_id(id: &str) -> (&str, Option<&str>) {
    match id.split_once('|') {
        Some((call_id, item_id)) => (call_id, Some(item_id)),
        None => (id, None),
    }
}

fn image_input(
    source: &crate::message::ImageSource,
    media_type: &crate::message::MediaType,
    explicit_auto_detail: bool,
) -> serde_json::Value {
    let image_url = match source {
        crate::message::ImageSource::Url { url } => url.clone(),
        crate::message::ImageSource::Base64 { data } => {
            format!("data:{};base64,{data}", media_type.as_str())
        }
        crate::message::ImageSource::Bytes { data } => {
            use base64::Engine;
            format!(
                "data:{};base64,{}",
                media_type.as_str(),
                base64::engine::general_purpose::STANDARD.encode(data)
            )
        }
    };
    let mut item = serde_json::json!({"type":"input_image","image_url":image_url});
    if explicit_auto_detail {
        item["detail"] = serde_json::json!("auto");
    }
    item
}

fn tool_output(
    result: &crate::message::ToolResultMessage,
    supports_images: bool,
) -> serde_json::Value {
    let text = result
        .content
        .iter()
        .filter_map(|content| match content {
            OutputContent::Text { text } => Some(text.as_str()),
            OutputContent::Image { .. } => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    let has_text = !crate::schema::ecma_number::js_trim(&text).is_empty();
    let has_images = result
        .content
        .iter()
        .any(|content| matches!(content, OutputContent::Image { .. }));
    if supports_images && has_images {
        let mut items = Vec::new();
        if result.is_error || has_text {
            let text = if result.is_error {
                format!("{TOOL_ERROR_MARKER}{text}")
            } else {
                text
            };
            items.push(serde_json::json!({"type":"input_text", "text":text}));
        }
        items.extend(result.content.iter().filter_map(|content| match content {
            OutputContent::Image { source, media_type } => {
                Some(image_input(source, media_type, true))
            }
            OutputContent::Text { .. } => None,
        }));
        return serde_json::Value::Array(items);
    }
    let content = if has_text {
        text
    } else if has_images {
        "(see attached image)".to_owned()
    } else {
        "(no tool output)".to_owned()
    };
    if result.is_error {
        serde_json::Value::String(format!("{TOOL_ERROR_MARKER}{content}"))
    } else {
        serde_json::Value::String(content)
    }
}

/// Convert the replay-projected messages to standard Responses input items.
///
/// `configuration_update_effort` (task 20.37): when set, one
/// `configuration_update` item carrying the reply's recorded effort is
/// inserted before each earlier same-identity assistant turn that recorded
/// a level, and a final item with this effort closes the list; earlier
/// input bytes never change between turns.
// The continuation owner converts only its freshly completed assistant turn;
// it has no temporal tool declarations and retains the existing internal seam.
pub(crate) fn convert_messages(
    messages: &[crate::message::Message],
    route: &crate::replay::ReplayRoute,
    grammar_input_properties: &std::collections::HashMap<String, String>,
    effort: Option<&str>,
) -> Vec<serde_json::Value> {
    convert_projected_messages(
        messages,
        route,
        grammar_input_properties,
        effort,
        &Default::default(),
        "system",
    )
    .expect("assistant continuation has no fallible tool declarations")
}

pub(crate) fn convert_projected_messages(
    messages: &[crate::message::Message],
    route: &crate::replay::ReplayRoute,
    grammar_input_properties: &std::collections::HashMap<String, String>,
    configuration_update_effort: Option<&str>,
    source: &crate::model_info::OpenAiResponsesSourceCompat,
    instruction_role: &str,
) -> Result<Vec<serde_json::Value>, ProviderError> {
    let mut input = Vec::new();
    let codex = route.wire == WireApi::OpenAiCodexResponses;
    let copilot_vision = route.provider == "github-copilot"
        && route.wire == crate::WireApi::OpenAiResponses
        && route.supports_images;
    let has_head = crate::transcript::get_initial_system_message(messages).is_some();
    let in_place_changes = source.supports_mid_convo_system_messages.unwrap_or(false)
        && source.supports_additional_tools.unwrap_or(false);
    let mut declared_inline = false;
    let mut unavailable_tools = Vec::new();
    // For Codex text IDs the initial system message and omitted history
    // turns do not consume an index. Each assistant message counts once.
    let mut history_index = 0;
    let configuration_item = |effort: &str| {
        serde_json::json!({
            "type": "configuration_update",
            "reasoning": {"effort": effort},
        })
    };
    for (index, message) in messages.iter().enumerate() {
        let is_head = index == 0 && has_head;
        let message_index = index.saturating_sub(usize::from(has_head));
        match message {
            crate::message::Message::User(user) => {
                let content: Vec<serde_json::Value> = user
                    .content
                    .iter()
                    .map(|content| match content {
                        crate::message::InputContent::Text { text } => {
                            serde_json::json!({"type":"input_text","text":text})
                        }
                        crate::message::InputContent::Image { source, media_type } => {
                            image_input(source, media_type, copilot_vision)
                        }
                    })
                    .collect();
                if codex && content.is_empty() {
                    continue;
                }
                if !codex
                    && content.len() == 1
                    && let Some(text) = content[0].get("text")
                {
                    input.push(serde_json::json!({"role":"user","content":text}));
                } else {
                    input.push(serde_json::json!({"role":"user","content":content}));
                }
            }
            crate::message::Message::Assistant(assistant) => {
                // Items follow the canonical block order: text and calls
                // interleave exactly as the turn produced them (AIR-012/
                // RP-03). Thinking blocks ride this wire only through the
                // 20.34 encrypted-reasoning parity, not as fabricated
                // visible items.
                let same = crate::replay::same_identity(assistant, route);
                let before_assistant = input.len();
                let mut text_index = 0;
                // Mid-conversation effort stamp (task 20.37): re-emit the
                // level this earlier turn ran under, before its items.
                if configuration_update_effort.is_some()
                    && same
                    && let Some(recorded) = assistant.provider_thinking_level.as_deref()
                {
                    input.push(configuration_item(recorded));
                }
                for content in &assistant.content {
                    match content {
                        AssistantContent::Text {
                            text: part,
                            signature,
                        } => {
                            let mut item = serde_json::json!({
                                "type":"message",
                                "role":"assistant",
                                "content":[{"type":"output_text","text":part,"annotations":[]}],
                                "status":"completed",
                            });
                            if codex {
                                apply_codex_text_signature(
                                    &mut item,
                                    signature.as_deref().filter(|_| same),
                                    history_index,
                                    text_index,
                                );
                                text_index += 1;
                            }
                            input.push(item);
                        }
                        AssistantContent::ToolCall { tool_call } => {
                            let (call_id, item_id) = split_packed_call_id(&tool_call.id);
                            if let Some(property) = grammar_input_properties.get(&tool_call.name) {
                                // Grammar custom call (task 20.11): replay
                                // restores the raw input string under its
                                // property, with the ctc_ item id.
                                let raw_input =
                                    serde_json::from_str::<serde_json::Value>(&tool_call.arguments)
                                        .ok()
                                        .and_then(|arguments| {
                                            arguments
                                                .get(property)
                                                .and_then(serde_json::Value::as_str)
                                                .map(String::from)
                                        })
                                        .unwrap_or_default();
                                let mut custom = serde_json::json!({
                                    "type":"custom_tool_call",
                                    "call_id":call_id,
                                    "name":tool_call.name,
                                    "input":raw_input,
                                    "status":"completed",
                                });
                                if same
                                    && let Some(item_id) =
                                        item_id.filter(|id| id.starts_with("ctc_"))
                                {
                                    custom["id"] = serde_json::json!(item_id);
                                }
                                if same && let Some(namespace) = &tool_call.namespace {
                                    custom["namespace"] = serde_json::json!(namespace);
                                }
                                input.push(custom);
                                continue;
                            }
                            // Same-identity replay restores both ids; a
                            // different-identity call omits the item id so
                            // the service's reasoning-pairing validation
                            // never fires on foreign history (pinned
                            // behavior).
                            let mut call = serde_json::json!({
                                "type":"function_call",
                                "call_id":call_id,
                                "name":tool_call.name,
                                "arguments":tool_call.arguments,
                                "status":"completed",
                            });
                            if same
                                && let Some(item_id) = item_id.filter(|id| id.starts_with("fc_"))
                            {
                                call["id"] = serde_json::json!(item_id);
                            }
                            if same && let Some(namespace) = &tool_call.namespace {
                                call["namespace"] = serde_json::json!(namespace);
                            }
                            input.push(call);
                        }
                        AssistantContent::Thinking { signature, .. } => {
                            // Encrypted reasoning replay (task 20.37): the
                            // persisted signature is the wire reasoning
                            // item; push it back verbatim so store:false
                            // multi-turn stays stateless. Unsigned thinking
                            // never fabricates an item.
                            if let Some(signature) = signature
                                && let Ok(item) =
                                    serde_json::from_str::<serde_json::Value>(signature)
                                && item.get("type").and_then(|t| t.as_str()) == Some("reasoning")
                            {
                                input.push(item);
                            }
                        }
                        AssistantContent::RedactedThinking { .. } => {}
                    }
                }
                if input.len() == before_assistant {
                    continue;
                }
            }
            crate::message::Message::System(system) => {
                unavailable_tools.retain(|name| {
                    !system
                        .tools_added
                        .iter()
                        .any(|tool| tool.name.as_str() == *name)
                });
                if !system.tools_added.is_empty()
                    && (in_place_changes
                        || (!is_head && source.supports_tool_search.unwrap_or(false)))
                {
                    let strict = source.supports_strict_mode.unwrap_or(matches!(
                        route.wire,
                        crate::WireApi::OpenAiCodexResponses | crate::WireApi::AzureOpenAiResponses
                    ));
                    let mut tools = convert_responses_tools(
                        &system.tools_added,
                        ResponsesToolOptions {
                            default_strict: if route.wire == crate::WireApi::OpenAiCodexResponses {
                                None
                            } else {
                                Some(false)
                            },
                            supports_strict_mode: strict,
                            supports_grammar_tools: source.supports_grammar_tools.unwrap_or(false),
                        },
                    )?
                    .tools;
                    if in_place_changes {
                        if declared_inline {
                            let mut notice = String::from(concat!(
                                "This is an incremental tools update. Previously declared tools remain available ",
                                "unless explicitly marked unavailable. A tool declared again here is available ",
                                "again, and its latest definition replaces the earlier one."
                            ));
                            if !unavailable_tools.is_empty() {
                                notice.push_str("\nStill unavailable: ");
                                notice.push_str(&unavailable_tools.join(", "));
                                notice.push('.');
                            }
                            input.push(
                                serde_json::json!({"role":instruction_role,"content":notice}),
                            );
                        }
                        declared_inline = true;
                        input.push(serde_json::json!({"type":"additional_tools","role":"developer","tools":tools}));
                    } else {
                        let names: Vec<_> = system
                            .tools_added
                            .iter()
                            .map(|tool| tool.name.as_str())
                            .collect();
                        let call_id = format!(
                            "pi_tool_load_{}",
                            crate::identity::short_hash(&format!(
                                "system:{message_index}:{}",
                                names.join(",")
                            ))
                        );
                        for tool in &mut tools {
                            tool["defer_loading"] = serde_json::json!(true);
                        }
                        input.push(serde_json::json!({"type":"tool_search_call","call_id":call_id,"execution":"client","status":"completed","arguments":{"query":names.join(" "),"limit":names.len()}}));
                        input.push(serde_json::json!({"type":"tool_search_output","call_id":call_id,"execution":"client","status":"completed","tools":tools}));
                    }
                }
                let mut text = if is_head {
                    crate::transcript::system_message_text(system)
                } else {
                    crate::transcript::render_system_message_update(system)
                };
                if in_place_changes {
                    let removed: Vec<_> = system
                        .tools_removed
                        .iter()
                        .filter(|tool| {
                            system
                                .tools_added
                                .iter()
                                .all(|added| added.name != tool.name)
                        })
                        .map(|tool| tool.name.as_str())
                        .collect();
                    if !removed.is_empty() {
                        if !text.is_empty() {
                            text.push_str("\n\n");
                        }
                        text.push_str(
                            "The following tools are no longer available. Do not call them:",
                        );
                        for name in removed {
                            text.push_str("\n- ");
                            text.push_str(name);
                            if !unavailable_tools.contains(&name) {
                                unavailable_tools.push(name);
                            }
                        }
                    }
                }
                if !text.is_empty() {
                    input.push(serde_json::json!({"role":instruction_role,"content":text}));
                }
            }
            crate::message::Message::ToolResult(result) => {
                let (call_id, _item_id) = split_packed_call_id(&result.tool_call_id);
                let item_type = if grammar_input_properties.contains_key(&result.tool_name) {
                    "custom_tool_call_output"
                } else {
                    "function_call_output"
                };
                input.push(serde_json::json!({
                    "type":item_type,
                    "call_id":call_id,
                    "output":tool_output(result, route.supports_images),
                }));
            }
        }
        if !is_head {
            history_index += 1;
        }
    }
    if let Some(effort) = configuration_update_effort {
        input.push(configuration_item(effort));
    }
    Ok(input)
}

/// Drain complete SSE frames while retaining an incomplete trailing frame.
pub(crate) fn drain_sse_frames(buffer: &mut String) -> Vec<SseFrame> {
    if buffer.contains('\r') {
        // A trailing CR after data may be the first half of a split CRLF.
        // A CR ending a blank line already completes a frame; a later LF is
        // only an empty delimiter and cannot split that frame's data lines.
        let pending_cr = buffer
            .strip_suffix('\r')
            .is_some_and(|prefix| !prefix.ends_with(['\r', '\n']));
        if pending_cr {
            buffer.pop();
        }
        *buffer = buffer.replace("\r\n", "\n").replace('\r', "\n");
        if pending_cr {
            buffer.push('\r');
        }
    }
    let mut frames = Vec::new();
    while let Some(index) = buffer.find("\n\n") {
        let chunk: String = buffer.drain(..index + 2).collect();
        frames.extend(parse_sse_frames(&chunk));
    }
    frames
}

#[cfg(test)]
mod tests {
    use super::{ParsedEvent, ResponsesEvent, ResponsesMapper, WireApi, drain_sse_frames};

    #[test]
    fn interleaved_grammar_views_keep_their_event_time_valid_json() {
        use crate::message::AssistantContent;
        use crate::stream::{AssistantStreamEvent, ToolCallArgumentMapper};
        use serde_json::{Value, json};

        let mut mapper = ResponsesMapper::new("azure", WireApi::AzureOpenAiResponses, "fixture");
        mapper.set_grammar_tools([("grammar".into(), "source".into())].into());
        let mut process = |data| {
            let ParsedEvent::Valid(event) = mapper.decode_json(data) else {
                panic!("invalid fixture frame");
            };
            mapper.process(event).into_iter().next().unwrap().unwrap()
        };
        let start = process(
            r#"{"type":"response.output_item.added","output_index":1,"item":{"type":"custom_tool_call","id":"ctc_2","name":"grammar","call_id":"call_2","input":"initial"}}"#,
        );
        process(
            r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc_1","name":"normal","call_id":"call_1"}}"#,
        );
        let early = process(
            r#"{"type":"response.custom_tool_call_input.delta","output_index":1,"delta":"\n☺\\"}"#,
        );
        let sibling = process(
            r#"{"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"n\":1}"}"#,
        );
        let close = process(
            r#"{"type":"response.custom_tool_call_input.done","output_index":1,"input":"initial\n☺\\\"tail"}"#,
        );
        let end = process(
            r#"{"type":"response.output_item.done","output_index":1,"item":{"type":"custom_tool_call","id":"ctc_2","name":"grammar","call_id":"call_2","input":"initial\n☺\\\"tail","arguments":"x"}}"#,
        );

        let grammar_args = |message: &crate::message::AssistantMessage| {
            let AssistantContent::ToolCall { tool_call } = &message.content[0] else {
                panic!("expected grammar block");
            };
            serde_json::from_str::<Value>(&tool_call.arguments).unwrap()
        };
        let mut transform = ToolCallArgumentMapper::new(|arguments: &str| {
            assert!(
                !arguments.starts_with(r#"{"source":"#),
                "decoded grammar path"
            );
            arguments.to_owned()
        })
        .with_string_field_transform(|key, text, _| {
            assert_eq!(key, "source");
            text.ends_with("tail").then(|| "[MASKED]".to_owned())
        });
        let AssistantStreamEvent::ToolCallStart { partial, .. } = start else {
            panic!()
        };
        assert_eq!(grammar_args(&partial), json!({"source": "initial"}));
        for event in [early, sibling] {
            let AssistantStreamEvent::ToolCallDelta { partial, .. } = event else {
                panic!()
            };
            assert_eq!(grammar_args(&partial), json!({"source": "initial\n☺\\"}));
            assert_eq!(
                grammar_args(&transform.map(&partial)),
                grammar_args(&partial)
            );
        }
        let AssistantStreamEvent::ToolCallDelta { partial, .. } = close else {
            panic!()
        };
        assert_eq!(
            grammar_args(&partial),
            json!({"source": "initial\n☺\\\"tail"})
        );
        assert_eq!(
            grammar_args(&transform.map(&partial)),
            json!({"source": "[MASKED]"})
        );
        let AssistantStreamEvent::ToolCallEnd {
            partial, tool_call, ..
        } = end
        else {
            panic!()
        };
        let expected = json!({"source": "initial\n☺\\\"tail"});
        assert_eq!(grammar_args(&partial), expected);
        assert_eq!(
            serde_json::from_str::<Value>(&tool_call.arguments).unwrap(),
            expected
        );
    }

    #[test]
    fn late_tool_frames_leave_final_arguments_and_retained_preview_unchanged() {
        use crate::message::{AssistantContent, ToolDef};
        use crate::stream::AssistantStreamEvent;

        let mut mapper = ResponsesMapper::new("openai", WireApi::OpenAiResponses, "gpt-5.4");
        mapper.set_strict_tools(vec![ToolDef {
            name: "tool".into(),
            description: String::new(),
            input_schema: serde_json::json!({"type":"object","properties":{"x":{"type":"number"}}}),
            constrained_sampling: None,
        }]);
        let mut process = |data| {
            let ParsedEvent::Valid(event) = mapper.decode_json(data) else {
                panic!("invalid Responses fixture");
            };
            mapper.process(event)
        };
        process(
            r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"tool"}}"#,
        );
        let early = process(
            r#"{"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"x\":1e0}"}"#,
        );
        let end = process(
            r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"tool"}}"#,
        );
        let [
            Ok(AssistantStreamEvent::ToolCallEnd {
                tool_call,
                partial: finalized,
                ..
            }),
        ] = end.as_slice()
        else {
            panic!("missing finalized tool call");
        };
        assert_eq!(tool_call.arguments, r#"{"x":1.0}"#);
        let late = process(
            r#"{"type":"response.function_call_arguments.delta","output_index":0,"delta":" "}"#,
        );
        assert!(late.is_empty());
        assert!(process(
            r#"{"type":"response.function_call_arguments.done","output_index":0,"arguments":"{}"}"#,
        ).is_empty());
        let [Ok(AssistantStreamEvent::ToolCallDelta { partial, .. })] = early.as_slice() else {
            panic!("missing tool argument delta");
        };
        let AssistantContent::ToolCall { tool_call } = &partial.content[0] else {
            panic!("missing partial tool arguments");
        };
        assert_eq!(tool_call.arguments, r#"{"x":1e0}"#);
        assert_eq!(mapper.partial.content, finalized.content);
    }

    #[test]
    fn end_of_another_tool_kind_leaves_the_original_slot_open() {
        let mut mapper = ResponsesMapper::new("openai", WireApi::OpenAiResponses, "gpt-5.4");
        let mut process = |data| {
            let ParsedEvent::Valid(event) = mapper.decode_json(data) else {
                panic!("invalid Responses fixture");
            };
            mapper.process(event)
        };
        process(
            r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"tool"}}"#,
        );
        process(
            r#"{"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"x\":1}"}"#,
        );
        assert!(process(
            r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"custom_tool_call","id":"ctc_wrong","call_id":"other","name":"wrong","input":"unrelated"}}"#,
        ).is_empty());
        assert!(matches!(
            process(r#"{"type":"response.completed","response":{"status":"completed"}}"#)
                .as_slice(),
            [Err(_)]
        ));
    }

    #[test]
    fn codex_terminal_normalization_is_wire_scoped_and_requires_a_response() {
        let responses = ResponsesMapper::new("openai", WireApi::OpenAiResponses, "gpt-5.4");
        assert!(matches!(
            responses.decode_json(r#"{"type":"response.done","response":{"status":"completed"}}"#),
            ParsedEvent::Valid(ResponsesEvent::Ignore)
        ));
        assert!(matches!(
            responses.decode_json(r#"{"type":"response.completed","response":{"status":42}}"#),
            ParsedEvent::Malformed { .. }
        ));
        assert!(matches!(
            responses.decode_json(
                r#"{"type":"response.completed","response":{"status":"completed","end_turn":true}}"#
            ),
            ParsedEvent::Valid(ResponsesEvent::Completed { end_turn: None, .. })
        ));
        let codex = ResponsesMapper::new("openai-codex", WireApi::OpenAiCodexResponses, "gpt-5.4");
        assert!(matches!(
            codex.decode_json(r#"{"type":"response.done"}"#),
            ParsedEvent::Malformed { .. }
        ));
    }

    #[test]
    fn split_sse_frame_is_retained_until_the_blank_line_arrives() {
        let mut buffer =
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Hel".to_owned();
        assert!(drain_sse_frames(&mut buffer).is_empty());
        assert!(!buffer.is_empty());

        buffer.push_str("lo\"}\n\n");
        let frames = drain_sse_frames(&mut buffer);

        assert_eq!(frames.len(), 1);
        assert_eq!(
            frames[0].data,
            r#"{"type":"response.output_text.delta","delta":"Hello"}"#
        );
        assert!(buffer.is_empty());
    }
}

#[cfg(test)]
mod fragmented_sse_tests {
    use super::*;

    #[test]
    fn multiline_frames_survive_every_line_ending_split() {
        for newline in ["\n", "\r\n", "\r"] {
            let wire = format!(
                "event: response.output_text.delta{newline}data: {{\"type\":\"response.output_text.delta\",{newline}data: \"delta\":\"hello\"}}{newline}{newline}"
            );
            let mut expected =
                vec![serde_json::json!({"type":"response.output_text.delta","delta":"hello"})];
            let expected_second =
                serde_json::from_str(&expected[0].to_string().replace("hello", "world")).unwrap();
            expected.push(expected_second);
            let wire = format!("{wire}{}", wire.replace("hello", "world"));
            for split in 0..=wire.len() {
                let mut buffer = wire[..split].to_owned();
                let mut actual = drain(&mut buffer);
                buffer.push_str(&wire[split..]);
                actual.extend(drain(&mut buffer));
                assert_eq!(actual, expected, "newline={newline:?}, split={split}");
            }
            for width in [1, 2, 3, 5, 7] {
                let mut buffer = String::new();
                let mut actual = Vec::new();
                for chunk in wire.as_bytes().chunks(width) {
                    buffer.push_str(std::str::from_utf8(chunk).unwrap());
                    actual.extend(drain(&mut buffer));
                }
                assert_eq!(actual, expected, "newline={newline:?}, width={width}");
            }
        }
    }

    fn drain(buffer: &mut String) -> Vec<serde_json::Value> {
        drain_sse_frames(buffer)
            .into_iter()
            .map(|frame| {
                assert_eq!(frame.event, "response.output_text.delta");
                serde_json::from_str(&frame.data).unwrap()
            })
            .collect()
    }
}
