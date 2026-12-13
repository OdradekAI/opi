//! Canonical replay projection (AIR-010/012/013/014, task 20.7).
//!
//! A replay projection turns a canonical message chronology into the
//! request-local view a provider wire consumes. It never mutates the
//! canonical history, never executes tools, never grants execution
//! permission, and never fabricates successful calls: every departure from
//! the canonical facts is either a recorded projection fact (collapse
//! mode) or a typed error raised before any request is built (strict
//! mode).
//!
//! Contract boundaries:
//! - Continuation identity is the exact wire, the provider and the
//!   requested model (RP-02). A history record without a stored wire is
//!   legacy-unknown and is never treated as same-identity (fail-closed).
//! - Cross-identity thinking is dropped entirely - readable, signed and
//!   redacted blocks alike. Same-identity replay keeps redacted data and signed
//!   blocks (including signed-empty ones) and drops blank unsigned
//!   thinking.
//! - Association pairs tool results with calls by batch position and
//!   source ID. A closed batch may reuse an ID string; inside one batch a
//!   duplicate call ID, a duplicate result, an orphan result or a
//!   result/call name mismatch is a typed association error. System
//!   messages between a call and its results are transparent to the
//!   batch and are emitted after them.
//! - A call with an unambiguous missing result is closed request-locally
//!   with an error stating the result is unavailable and the execution
//!   effect is unknown. When the failed call view is omitted, ordinary
//!   user-role failure context carries the error without an orphan tool
//!   result. It never claims the tool was not executed and never re-executes
//!   it; only a trusted Agent path records known non-execution (AIR-012/RP-09).
//! - Failed assistant turns (`StopReason::Error`/`Aborted`) and their
//!   linked non-execution results are omitted from the wire as a closed
//!   unit; the canonical history keeps them (AIR-013/RP-04). `Length`
//!   turns stay on the wire with their expressible pairs; length never
//!   grants execution permission anywhere in this projection.
//! - A malformed proposal (`ToolCall::arguments_error`) is replayed as its
//!   raw text when the wire accepts string arguments, and replaced by an
//!   explicit user-role failure context when the wire only accepts objects.
//!   Only a trusted `not_executed` fact permits that claim; absent results
//!   remain unavailable with unknown effects, and recorded possible effects
//!   cause a typed error. Raw errors, arguments and result details never enter
//!   the failure context (RP-08).
//! - Wire IDs are legalized request-locally (charset and length limits)
//!   with a stable bijective mapping applied synchronously to calls and
//!   results; the canonical IDs and any execution/evidence identity are
//!   untouched (RP-07).
//! - Images: a route that does not support images receives explicit text
//!   placeholders (known text-only models are additionally rejected
//!   before dispatch by the capability preflight); supported routes keep
//!   real image blocks with their tool association, order and failure
//!   flag. Private `details` never enter the wire and URL sources are
//!   passed through, never downloaded (AIR-014).

pub use crate::types::replay::*;

use crate::message::{
    AssistantContent, AssistantMessage, ImageSource, InputContent, MediaType, Message,
    OutputContent, ToolCall, ToolNotExecutedReason, ToolResultMessage, UserMessage,
};
use crate::model_info::WireApi;
use crate::stream::StopReason;

/// Text emitted in place of user images on routes without image input.
const NON_VISION_USER_IMAGE_PLACEHOLDER: &str = "(image omitted: model does not support images)";
/// Text emitted in place of tool-result images on routes without image input.
const NON_VISION_TOOL_IMAGE_PLACEHOLDER: &str =
    "(tool image omitted: model does not support images)";

/// Continuation-identity check shared by the replay projection and wire
/// serializers that need per-message provenance (exact wire + provider +
/// requested model; legacy-unknown is never same, RP-02).
pub fn same_identity(assistant: &AssistantMessage, route: &ReplayRoute) -> bool {
    assistant.wire == Some(route.wire)
        && assistant.provider == route.provider
        && assistant.model == route.model
}

/// Image-input capability for the route from the provider's model
/// catalog. An unknown model defaults to permissive (`true`): the
/// capability preflight (`validate_request_for_model`) is the typed
/// rejection boundary for known text-only models, and an unknown model
/// has no attested text-only fact to reject on.
pub fn supports_images_in_catalog(models: &[crate::model_info::ModelInfo], model_id: &str) -> bool {
    models
        .iter()
        .find(|model| model.id == model_id)
        .is_none_or(|model| model.capabilities.supports_images)
}

/// Map a replay failure onto the provider error surface so adapter
/// request construction can fail typed before authorization or network
/// use (association errors are configuration of the request history, not
/// transport conditions).
impl From<ReplayError> for crate::provider::ProviderError {
    fn from(error: ReplayError) -> Self {
        Self::Config(crate::provider::ProviderErrorSummary::sanitized(
            error.to_string(),
        ))
    }
}

/// Whether the wire's tool-call arguments field accepts raw JSON text
/// (Chat, Responses families) or requires a JSON object value
/// (Anthropic, Bedrock, Google families). Malformed proposals are only
/// wire-expressible on the string side.
fn wire_accepts_string_arguments(wire: WireApi) -> bool {
    matches!(
        wire,
        WireApi::OpenAiCompletions
            | WireApi::MistralConversations
            | WireApi::AzureOpenAiCompletions
            | WireApi::OpenAiResponses
            | WireApi::OpenAiCodexResponses
    )
}

/// Wire ID constraints applied request-locally (RP-07). `None` means the
/// wire accepts arbitrary non-empty ID strings.
fn wire_id_constraints(wire: WireApi) -> Option<(usize, bool)> {
    match wire {
        // ^[a-zA-Z0-9_-]+$, max 64 chars (Anthropic Messages; Bedrock
        // Converse applies the same shape to toolUseId).
        WireApi::AnthropicMessages | WireApi::BedrockConverseStream => Some((64, true)),
        _ => None,
    }
}

/// FNV-1a 64-bit: stable, dependency-free digest for readable ID suffixes.
fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// Legalize one wire ID under the route's constraints. The mapping is a
/// preferred spelling; the request-local allocation table resolves actual
/// collisions, including legal source IDs that match a generated spelling.
/// Empty input maps to a synthesized non-empty ID rather than being passed through.
fn legalize_wire_id(id: &str, constraints: Option<(usize, bool)>) -> String {
    let Some((max_len, restricted_charset)) = constraints else {
        return if id.is_empty() {
            format!("call_{:016x}", fnv1a64(id.as_bytes()))
        } else {
            id.to_owned()
        };
    };
    let sanitized: String = if restricted_charset {
        id.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                    c
                } else {
                    '-'
                }
            })
            .collect()
    } else {
        id.to_owned()
    };
    if sanitized.len() <= max_len && !sanitized.is_empty() && sanitized == id {
        return sanitized;
    }
    // Reserve room for a 17-char hash suffix ("_" + 16 hex digits) inside
    // the limit. The request-local allocation table handles hash collisions.
    let budget = max_len.saturating_sub(17).max(1);
    let prefix: String = sanitized.chars().take(budget).collect();
    format!("{prefix}_{:016x}", fnv1a64(id.as_bytes()))
}

fn chat_replay_id(id: &str, provider: &str) -> Option<String> {
    if let Some((call, item)) = id.split_once('|') {
        let sanitize = |part: &str| {
            part.encode_utf16()
                .map(|unit| match u8::try_from(unit).ok() {
                    Some(byte) if byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-') => {
                        char::from(byte)
                    }
                    _ => '_',
                })
                .collect::<String>()
        };
        let call = sanitize(call);
        let combined = if item.is_empty() {
            call.clone()
        } else {
            format!("{call}_{}", sanitize(item))
        };
        if combined.len() <= 40 && !combined.is_empty() {
            return Some(combined);
        }
        let hash = crate::identity::short_hash(id);
        let suffix = &hash[..hash.len().min(8)];
        let prefix = &call[..call.len().min(40 - suffix.len() - 1)];
        return Some(format!("{prefix}_{suffix}"));
    }
    (provider == "openai" && id.encode_utf16().count() > 40)
        .then(|| String::from_utf16_lossy(&id.encode_utf16().take(40).collect::<Vec<_>>()))
}

/// One registered call in the open batch: the canonical call plus its
/// projection disposition.
struct BatchCall {
    tool_call: ToolCall,
    /// The paired wire ID, absent when the proposal was omitted.
    wire_id: Option<String>,
    not_executed: Option<ToolNotExecutedReason>,
}

struct ReplayState<'a> {
    route: &'a ReplayRoute,
    projection: ReplayProjection,
    id_constraints: Option<(usize, bool)>,
    wire_ids: std::collections::BTreeMap<(String, String), String>,
    used_wire_ids: std::collections::BTreeSet<String>,
    out: Vec<Message>,
    facts: ReplayFacts,
    strict_losses: Vec<ReplayLoss>,
    open_batch: Vec<BatchCall>,
    answered: Vec<String>,
    held_systems: Vec<Message>,
    /// An omitted failed turn still owns a normal association batch.
    failed_batch: bool,
    timestamp_ms: i64,
}

impl<'a> ReplayState<'a> {
    fn legalize(&mut self, id: &str, same: bool) -> String {
        let mut max_len = self.id_constraints.map(|(len, _)| len);
        let mut preferred = legalize_wire_id(id, self.id_constraints);
        if matches!(
            self.route.wire,
            WireApi::OpenAiCompletions | WireApi::AzureOpenAiCompletions
        ) {
            if self.route.provider == "openai" || preferred.contains('|') {
                max_len = Some(40);
            }
            if !same && let Some(chat_id) = chat_replay_id(id, &self.route.provider) {
                preferred = chat_id;
            }
        }
        let key = (id.to_owned(), preferred.clone());
        if let Some(allocated) = self.wire_ids.get(&key) {
            return allocated.clone();
        }
        let mut legalized = preferred.clone();
        let mut collision = 0usize;
        while self.used_wire_ids.contains(&legalized) {
            collision += 1;
            let suffix = format!("_{collision}");
            let budget = max_len.map_or(preferred.len(), |max_len| {
                max_len.saturating_sub(suffix.len())
            });
            legalized = format!(
                "{}{suffix}",
                preferred.chars().take(budget).collect::<String>()
            );
        }
        self.used_wire_ids.insert(legalized.clone());
        self.wire_ids.insert(key, legalized.clone());
        if legalized != id {
            self.facts.record(ReplayLoss::WireIdRemap {
                from: id.to_owned(),
                to: legalized.clone(),
            });
        }
        legalized
    }

    fn same_identity(&self, assistant: &AssistantMessage) -> bool {
        same_identity(assistant, self.route)
    }

    fn strict(&mut self, loss: ReplayLoss) {
        if self.projection == ReplayProjection::Strict {
            self.strict_losses.push(loss);
        }
    }

    fn close_batch(&mut self) {
        let batch = std::mem::take(&mut self.open_batch);
        let mut malformed_non_execution = Vec::new();
        let mut omitted_unavailable = Vec::new();
        for (index, call) in batch.iter().enumerate() {
            if self.failed_batch && self.answered.contains(&call.tool_call.id) {
                // A result is answered here only after its trusted
                // non-execution fact has passed the association checks.
                continue;
            }
            let Some(wire_id) = &call.wire_id else {
                if let Some(reason) = call.not_executed {
                    malformed_non_execution.push(serde_json::json!({
                        "batch_call": index,
                        "tool_name": call.tool_call.name,
                        "reason_code": reason,
                    }));
                } else {
                    omitted_unavailable.push(serde_json::json!({
                        "batch_call": index,
                        "tool_name": call.tool_call.name,
                    }));
                    self.strict(ReplayLoss::SynthesizedMissingResult {
                        tool_call_id: call.tool_call.id.clone(),
                    });
                    self.facts.record(ReplayLoss::SynthesizedMissingResult {
                        tool_call_id: call.tool_call.id.clone(),
                    });
                }
                continue;
            };
            if self.answered.contains(&call.tool_call.id) {
                continue;
            }
            self.strict(ReplayLoss::SynthesizedMissingResult {
                tool_call_id: call.tool_call.id.clone(),
            });
            self.facts.record(ReplayLoss::SynthesizedMissingResult {
                tool_call_id: call.tool_call.id.clone(),
            });
            self.out.push(Message::ToolResult(ToolResultMessage {
                tool_call_id: wire_id.clone(),
                tool_name: call.tool_call.name.clone(),
                content: vec![OutputContent::Text {
                    text: format!(
                        "Result unavailable: no result was recorded for tool call '{}' \
                         ('{}'); this request did not execute the tool and its \
                         execution effect is unknown.",
                        call.tool_call.id, call.tool_call.name
                    ),
                }],
                details: None,
                is_error: true,
                not_executed: None,
                truncated: false,
                timestamp_ms: self.timestamp_ms,
            }));
        }
        let mut failure_content = Vec::new();
        if !malformed_non_execution.is_empty() {
            failure_content.push(InputContent::Text {
                text: format!(
                    "{MALFORMED_PROPOSAL_NOTE_PREFIX} {}",
                    serde_json::json!({ "calls": malformed_non_execution })
                ),
            });
        }
        if !omitted_unavailable.is_empty() {
            failure_content.push(InputContent::Text {
                text: format!(
                    "Result unavailable: omitted tool proposals have no recorded results; \
                     their execution effect is unknown. {}",
                    serde_json::json!({ "calls": omitted_unavailable })
                ),
            });
        }
        if !failure_content.is_empty() {
            self.out.push(Message::User(UserMessage {
                content: failure_content,
                timestamp_ms: self.timestamp_ms,
            }));
        }
        self.answered.clear();
        self.failed_batch = false;
        self.out.append(&mut self.held_systems);
    }

    fn push_assistant(&mut self, assistant: &AssistantMessage) -> Result<(), ReplayError> {
        let same = self.same_identity(assistant);
        let string_args = wire_accepts_string_arguments(self.route.wire);
        let mut content: Vec<AssistantContent> = Vec::new();
        let mut calls: Vec<BatchCall> = Vec::new();
        let mut dropped_thinking = 0usize;

        for block in &assistant.content {
            match block {
                AssistantContent::Thinking {
                    thinking,
                    signature,
                } => {
                    if !same {
                        dropped_thinking += 1;
                        continue;
                    }
                    let signed = signature
                        .as_ref()
                        .is_some_and(|signature| !signature.is_empty());
                    let blank = crate::schema::ecma_number::js_trim(thinking).is_empty();
                    if signed || !blank {
                        content.push(block.clone());
                    }
                    // Blank unsigned thinking carries no replayable
                    // material and is dropped on every wire (including
                    // same-identity ones).
                }
                AssistantContent::RedactedThinking { .. } => {
                    if same {
                        content.push(block.clone());
                    } else {
                        dropped_thinking += 1;
                    }
                }
                AssistantContent::Text { text, signature } => {
                    content.push(AssistantContent::Text {
                        text: text.clone(),
                        signature: if same { signature.clone() } else { None },
                    })
                }
                AssistantContent::ToolCall { tool_call } => {
                    if calls.iter().any(|c| c.tool_call.id == tool_call.id) {
                        // Duplicate call IDs inside one batch are an
                        // association error regardless of policy.
                        return Err(ReplayError::DuplicateCallInBatch {
                            tool_call_id: tool_call.id.clone(),
                        });
                    }
                    // Legacy records without the AIR-048 error mark are
                    // still checked by parse: an unmarked malformed string
                    // must not fabricate an empty object downstream.
                    let unrepresentable = !string_args
                        && (tool_call.arguments_error.is_some()
                            || serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(
                                &tool_call.arguments,
                            )
                            .is_err());
                    let wire_id = if unrepresentable {
                        self.strict(ReplayLoss::MalformedFailureContext {
                            tool_call_id: tool_call.id.clone(),
                        });
                        self.facts.record(ReplayLoss::MalformedFailureContext {
                            tool_call_id: tool_call.id.clone(),
                        });
                        None
                    } else {
                        let mut projected = tool_call.clone();
                        let wire_id = self.legalize(&tool_call.id, same);
                        projected.id = wire_id.clone();
                        if !same {
                            projected.signature = None;
                        }
                        content.push(AssistantContent::ToolCall {
                            tool_call: projected,
                        });
                        Some(wire_id)
                    };
                    calls.push(BatchCall {
                        tool_call: tool_call.clone(),
                        wire_id,
                        not_executed: None,
                    });
                }
            }
        }
        if dropped_thinking > 0 {
            self.strict(ReplayLoss::DroppedThinkingBlocks {
                count: dropped_thinking,
            });
            self.facts.record(ReplayLoss::DroppedThinkingBlocks {
                count: dropped_thinking,
            });
        }

        if content.is_empty() && calls.is_empty() {
            // Every block was projected away (typically a cross-identity
            // thinking-only turn); an empty assistant message would be
            // rejected by the wire, so the turn collapses to nothing. Any
            // results that follow belong to no open batch and are closed
            // by the orphan rule.
            self.open_batch = calls;
            self.answered.clear();
            return Ok(());
        }
        self.open_batch = calls;
        self.answered.clear();
        let mut projected = assistant.clone();
        projected.content = content;
        if !projected.content.is_empty() {
            self.out.push(Message::Assistant(projected));
        }
        Ok(())
    }
}

/// Replace each contiguous run of user images with one text placeholder.
fn downgrade_user_images(content: &[InputContent], placeholder: &str) -> Vec<InputContent> {
    let mut result = Vec::new();
    let mut previous_was_placeholder = false;
    for block in content {
        match block {
            InputContent::Image { .. } => {
                if !previous_was_placeholder {
                    result.push(InputContent::Text {
                        text: placeholder.to_owned(),
                    });
                }
                previous_was_placeholder = true;
            }
            InputContent::Text { text } => {
                previous_was_placeholder = text == placeholder;
                result.push(block.clone());
            }
        }
    }
    result
}

/// Replace image runs in tool-result content with explicit placeholders.
fn result_text_with_image_notes<'a>(
    content: &'a [OutputContent],
    placeholder: &'a str,
) -> impl Iterator<Item = &'a str> {
    let mut previous_was_placeholder = false;
    content.iter().filter_map(move |block| match block {
        OutputContent::Image { .. } => {
            (!std::mem::replace(&mut previous_was_placeholder, true)).then_some(placeholder)
        }
        OutputContent::Text { text } => {
            previous_was_placeholder = text == placeholder;
            Some(text.as_str())
        }
    })
}

fn downgrade_result_images(content: &[OutputContent], placeholder: &str) -> Vec<OutputContent> {
    result_text_with_image_notes(content, placeholder)
        .map(|text| OutputContent::Text {
            text: text.to_owned(),
        })
        .collect()
}

/// Error-result text with in-place image notes and the images to attach after the batch.
#[derive(Debug, PartialEq)]
pub struct SplitErrorToolResult<'a> {
    pub content: Vec<&'a str>,
    pub caption: String,
    pub images: Vec<(&'a ImageSource, MediaType)>,
}

/// Split an error result for transports that reject images inside error results.
/// The original text blocks and one note per image run remain in their original
/// order. Emit the caption and images after the turn's tool results.
pub fn split_error_tool_result_images(
    result: &ToolResultMessage,
) -> Option<SplitErrorToolResult<'_>> {
    if !result.is_error {
        return None;
    }
    let images: Vec<_> = result
        .content
        .iter()
        .filter_map(|block| match block {
            OutputContent::Image { source, media_type } => Some((source, *media_type)),
            OutputContent::Text { .. } => None,
        })
        .collect();
    if images.is_empty() {
        return None;
    }
    Some(SplitErrorToolResult {
        content: result_text_with_image_notes(
            &result.content,
            "(image attached after the tool results)",
        )
        .collect(),
        caption: format!(
            "Images from the error result of tool call {} ({}):",
            result.tool_call_id, result.tool_name
        ),
        images,
    })
}

/// Project a canonical chronology into the request-local wire view.
///
/// The input is the body message list after the transcript projection
/// (leading system entry removed by
/// [`crate::transcript::without_initial_system_message`]); mid-conversation
/// system entries are handled here and stay transparent to tool-call
/// batches. Association errors and strict-policy losses are raised as
/// [`ReplayError`] before any request is built; collapse-mode departures
/// are recorded in [`ReplayFacts`].
pub fn project_replay(
    messages: &[Message],
    route: &ReplayRoute,
    projection: ReplayProjection,
) -> Result<ReplayOutput, ReplayError> {
    let mut state = ReplayState {
        route,
        projection,
        id_constraints: wire_id_constraints(route.wire),
        wire_ids: std::collections::BTreeMap::new(),
        used_wire_ids: std::collections::BTreeSet::new(),
        out: Vec::new(),
        facts: ReplayFacts::default(),
        strict_losses: Vec::new(),
        open_batch: Vec::new(),
        answered: Vec::new(),
        held_systems: Vec::new(),
        failed_batch: false,
        timestamp_ms: 0,
    };

    for message in messages {
        match message {
            Message::Assistant(assistant) => {
                state.close_batch();
                match assistant.stop_reason {
                    StopReason::Error | StopReason::Aborted => {
                        let mut tool_call_ids = Vec::new();
                        for block in &assistant.content {
                            if let AssistantContent::ToolCall { tool_call } = block {
                                if tool_call_ids.contains(&tool_call.id) {
                                    return Err(ReplayError::DuplicateCallInBatch {
                                        tool_call_id: tool_call.id.clone(),
                                    });
                                }
                                tool_call_ids.push(tool_call.id.clone());
                                state.open_batch.push(BatchCall {
                                    tool_call: tool_call.clone(),
                                    wire_id: None,
                                    not_executed: None,
                                });
                            }
                        }
                        state.strict(ReplayLoss::OmittedFailedAssistant {
                            stop_reason: assistant.stop_reason,
                            tool_call_ids: tool_call_ids.clone(),
                        });
                        state.facts.record(ReplayLoss::OmittedFailedAssistant {
                            stop_reason: assistant.stop_reason,
                            tool_call_ids: tool_call_ids.clone(),
                        });
                        state.failed_batch = true;
                    }
                    _ => state.push_assistant(assistant)?,
                }
            }
            Message::ToolResult(result) => {
                let call = state
                    .open_batch
                    .iter_mut()
                    .find(|c| c.tool_call.id == result.tool_call_id)
                    .ok_or_else(|| ReplayError::OrphanResult {
                        tool_call_id: result.tool_call_id.clone(),
                    })?;
                if state.answered.contains(&result.tool_call_id) {
                    return Err(ReplayError::DuplicateResult {
                        tool_call_id: result.tool_call_id.clone(),
                    });
                }
                if result.tool_name != call.tool_call.name {
                    return Err(ReplayError::ResultNameMismatch {
                        tool_call_id: result.tool_call_id.clone(),
                        call_name: call.tool_call.name.clone(),
                        result_name: result.tool_name.clone(),
                    });
                }
                state.answered.push(result.tool_call_id.clone());
                let Some(wire_id) = &call.wire_id else {
                    if result.not_executed.is_none() || !result.is_error {
                        return Err(ReplayError::MissingNonExecutionFact {
                            tool_call_id: result.tool_call_id.clone(),
                        });
                    }
                    call.not_executed = result.not_executed;
                    continue;
                };
                let mut projected = result.clone();
                projected.tool_call_id = wire_id.clone();
                if !state.route.supports_images {
                    let before = projected
                        .content
                        .iter()
                        .filter(|c| matches!(c, OutputContent::Image { .. }))
                        .count();
                    if before > 0 {
                        projected.content = downgrade_result_images(
                            &projected.content,
                            NON_VISION_TOOL_IMAGE_PLACEHOLDER,
                        );
                        state.strict(ReplayLoss::ImagePlaceholder { count: before });
                        state
                            .facts
                            .record(ReplayLoss::ImagePlaceholder { count: before });
                    }
                }
                state.out.push(Message::ToolResult(projected));
            }
            Message::System(_) => {
                if !state.open_batch.is_empty() {
                    // Transparent to the batch: held back until the
                    // batch's results (synthetic ones included) are
                    // emitted, so it never splits a call from its result.
                    state.held_systems.push(message.clone());
                } else {
                    state.out.push(message.clone());
                }
            }
            Message::User(user) => {
                state.close_batch();
                let mut projected = user.clone();
                if !state.route.supports_images {
                    let before = projected
                        .content
                        .iter()
                        .filter(|c| matches!(c, InputContent::Image { .. }))
                        .count();
                    if before > 0 {
                        projected.content = downgrade_user_images(
                            &projected.content,
                            NON_VISION_USER_IMAGE_PLACEHOLDER,
                        );
                        state.strict(ReplayLoss::ImagePlaceholder { count: before });
                        state
                            .facts
                            .record(ReplayLoss::ImagePlaceholder { count: before });
                    }
                }
                state.out.push(Message::User(projected));
            }
        }
    }
    state.close_batch();

    if !state.strict_losses.is_empty() {
        return Err(ReplayError::StrictLoss(std::mem::take(
            &mut state.strict_losses,
        )));
    }
    Ok(ReplayOutput {
        messages: state.out,
        facts: state.facts,
    })
}

/// Explicit failure-context marker prefix for unrepresentable malformed
/// proposals. Adapters and tests can recognize projected failure notes.
pub const MALFORMED_PROPOSAL_NOTE_PREFIX: &str = "[opi:tool-call-not-executed:v1]";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::{InputContent, OutputContent, ToolCall, ToolResultMessage, UserMessage};
    use crate::stream::StopReason;
    use serde_json::json;

    fn route(wire: WireApi) -> ReplayRoute {
        ReplayRoute {
            wire,
            provider: "p".into(),
            model: "m".into(),
            supports_images: true,
        }
    }

    fn user(text: &str) -> Message {
        Message::User(UserMessage {
            content: vec![InputContent::Text { text: text.into() }],
            timestamp_ms: 0,
        })
    }

    fn assistant(content: Vec<AssistantContent>, stop_reason: StopReason) -> AssistantMessage {
        AssistantMessage {
            projection: None,
            content,
            api: crate::ApiKind::Anthropic,
            provider: "p".into(),
            model: "m".into(),
            response_model: None,
            response_id: None,
            usage: Default::default(),
            stop_reason,
            error_message: None,
            timestamp_ms: 0,
            wire: Some(WireApi::AnthropicMessages),
            diagnostics: Vec::new(),
            duration_ms: None,
            raw_stop_reason: None,
            provider_thinking_level: None,
            deferred: None,
        }
    }

    fn call(id: &str, name: &str) -> AssistantContent {
        AssistantContent::ToolCall {
            tool_call: ToolCall {
                id: id.into(),
                name: name.into(),
                arguments: "{}".into(),
                namespace: None,
                arguments_error: None,
                signature: None,
            },
        }
    }

    fn result(id: &str, name: &str) -> Message {
        Message::ToolResult(ToolResultMessage {
            tool_call_id: id.into(),
            tool_name: name.into(),
            content: vec![OutputContent::Text { text: "ok".into() }],
            details: None,
            is_error: false,
            not_executed: None,
            truncated: false,
            timestamp_ms: 0,
        })
    }

    fn not_executed_result(id: &str, name: &str) -> Message {
        let mut message = result(id, name);
        if let Message::ToolResult(result) = &mut message {
            result.is_error = true;
            result.not_executed = Some(ToolNotExecutedReason::InvalidJson);
        }
        message
    }

    #[test]
    fn closed_batches_may_reuse_ids() {
        let messages = vec![
            user("q"),
            Message::Assistant(assistant(vec![call("fc_0", "a")], StopReason::ToolUse)),
            result("fc_0", "a"),
            Message::Assistant(assistant(vec![call("fc_0", "a")], StopReason::ToolUse)),
            result("fc_0", "a"),
        ];
        let out = project_replay(
            &messages,
            &route(WireApi::AnthropicMessages),
            ReplayProjection::NativeOrCollapse,
        )
        .unwrap();
        assert_eq!(out.messages.len(), 5);
        assert!(out.facts.losses.is_empty());
    }

    #[test]
    fn duplicate_call_in_batch_fails() {
        let messages = vec![
            user("q"),
            Message::Assistant(assistant(
                vec![call("x", "a"), call("x", "b")],
                StopReason::ToolUse,
            )),
        ];
        let error = project_replay(
            &messages,
            &route(WireApi::AnthropicMessages),
            ReplayProjection::NativeOrCollapse,
        )
        .unwrap_err();
        assert_eq!(
            error,
            ReplayError::DuplicateCallInBatch {
                tool_call_id: "x".into()
            }
        );
    }

    #[test]
    fn orphan_and_duplicate_results_fail() {
        let base = vec![
            user("q"),
            Message::Assistant(assistant(vec![call("x", "a")], StopReason::ToolUse)),
        ];
        let orphan = project_replay(
            &[base.clone(), vec![result("nope", "a")]].concat(),
            &route(WireApi::AnthropicMessages),
            ReplayProjection::NativeOrCollapse,
        )
        .unwrap_err();
        assert_eq!(
            orphan,
            ReplayError::OrphanResult {
                tool_call_id: "nope".into()
            }
        );

        let duplicate = project_replay(
            &[base, vec![result("x", "a"), result("x", "a")]].concat(),
            &route(WireApi::AnthropicMessages),
            ReplayProjection::NativeOrCollapse,
        )
        .unwrap_err();
        assert_eq!(
            duplicate,
            ReplayError::DuplicateResult {
                tool_call_id: "x".into()
            }
        );

        // A result after the batch closed (a user turn ends it) is an
        // orphan even for an ID the closed batch used.
        let late = project_replay(
            &[
                vec![
                    user("q"),
                    Message::Assistant(assistant(vec![call("x", "a")], StopReason::ToolUse)),
                ],
                vec![result("x", "a")],
                vec![user("next turn")],
                vec![result("x", "a")],
            ]
            .concat(),
            &route(WireApi::AnthropicMessages),
            ReplayProjection::NativeOrCollapse,
        )
        .unwrap_err();
        assert_eq!(
            late,
            ReplayError::OrphanResult {
                tool_call_id: "x".into()
            }
        );
    }

    #[test]
    fn result_name_mismatch_fails() {
        let messages = vec![
            user("q"),
            Message::Assistant(assistant(vec![call("x", "a")], StopReason::ToolUse)),
            result("x", "other"),
        ];
        let error = project_replay(
            &messages,
            &route(WireApi::AnthropicMessages),
            ReplayProjection::NativeOrCollapse,
        )
        .unwrap_err();
        assert_eq!(
            error,
            ReplayError::ResultNameMismatch {
                tool_call_id: "x".into(),
                call_name: "a".into(),
                result_name: "other".into(),
            }
        );
    }

    #[test]
    fn system_between_call_and_results_is_batch_transparent() {
        let system = Message::System(crate::transcript::SystemMessage {
            content: "mid".into(),
            ..Default::default()
        });
        let messages = vec![
            user("q"),
            Message::Assistant(assistant(vec![call("x", "a")], StopReason::ToolUse)),
            system.clone(),
            result("x", "a"),
        ];
        let out = project_replay(
            &messages,
            &route(WireApi::AnthropicMessages),
            ReplayProjection::NativeOrCollapse,
        )
        .unwrap();
        // The system entry moves after the pair instead of splitting it,
        // and no synthetic result is synthesized for the still-answered
        // call.
        let positions: Vec<&str> = out
            .messages
            .iter()
            .filter_map(|m| match m {
                Message::System(_) => Some("system"),
                Message::ToolResult(_) => Some("result"),
                _ => None,
            })
            .collect();
        assert_eq!(positions, ["result", "system"]);
        assert!(out.facts.losses.is_empty());
    }

    #[test]
    fn missing_result_closes_request_locally_with_unknown_effect() {
        let messages = vec![
            user("q"),
            Message::Assistant(assistant(vec![call("x", "a")], StopReason::ToolUse)),
            user("next turn"),
        ];
        let out = project_replay(
            &messages,
            &route(WireApi::AnthropicMessages),
            ReplayProjection::NativeOrCollapse,
        )
        .unwrap();
        let synthesized = out
            .messages
            .iter()
            .find_map(|m| match m {
                Message::ToolResult(t) => Some(t.clone()),
                _ => None,
            })
            .expect("synthetic result");
        assert!(synthesized.is_error);
        let text = match &synthesized.content[0] {
            OutputContent::Text { text } => text.clone(),
            _ => String::new(),
        };
        assert!(text.contains("Result unavailable"));
        assert!(text.contains("execution effect is unknown"));
        assert!(!text.to_lowercase().contains("not executed"));
        // Canonical input untouched: no mutation of the source slice is
        // possible (shared reference), and the projection records the loss.
        assert!(out
            .facts
            .losses
            .iter()
            .any(|l| matches!(l, ReplayLoss::SynthesizedMissingResult { tool_call_id } if tool_call_id == "x")));

        // Strict rejects the same history before any request is built.
        let error = project_replay(
            &messages,
            &route(WireApi::AnthropicMessages),
            ReplayProjection::Strict,
        )
        .unwrap_err();
        assert!(matches!(error, ReplayError::StrictLoss(_)));
    }

    #[test]
    fn cross_identity_drops_all_thinking_without_text_conversion() {
        let mut foreign = assistant(
            vec![
                AssistantContent::Thinking {
                    thinking: "readable reasoning".into(),
                    signature: Some("sig".into()),
                },
                AssistantContent::RedactedThinking {
                    data: "opaque-data".into(),
                },
                AssistantContent::Text {
                    text: "answer".into(),
                    signature: None,
                },
            ],
            StopReason::Stop,
        );
        foreign.provider = "other".into();
        let messages = vec![user("q"), Message::Assistant(foreign)];
        let out = project_replay(
            &messages,
            &route(WireApi::AnthropicMessages),
            ReplayProjection::NativeOrCollapse,
        )
        .unwrap();
        let body = serde_json::to_string(&out.messages).unwrap();
        assert!(!body.contains("readable reasoning"));
        assert!(!body.contains("sig"));
        assert!(!body.contains("opaque-data"));
        assert!(body.contains("answer"));
        assert!(
            out.facts
                .losses
                .iter()
                .any(|l| matches!(l, ReplayLoss::DroppedThinkingBlocks { count: 2 }))
        );

        // Same identity keeps signed and redacted blocks, including a
        // signed-empty one, and drops blank unsigned thinking.
        let same = assistant(
            vec![
                AssistantContent::Thinking {
                    thinking: String::new(),
                    signature: Some("sig".into()),
                },
                AssistantContent::RedactedThinking {
                    data: "opaque-data".into(),
                },
                AssistantContent::Thinking {
                    thinking: "   ".into(),
                    signature: None,
                },
                AssistantContent::Thinking {
                    thinking: "real reasoning".into(),
                    signature: None,
                },
            ],
            StopReason::Stop,
        );
        let out = project_replay(
            &[user("q"), Message::Assistant(same)],
            &route(WireApi::AnthropicMessages),
            ReplayProjection::NativeOrCollapse,
        )
        .unwrap();
        let body = serde_json::to_string(&out.messages).unwrap();
        assert!(body.contains("sig"));
        assert!(body.contains("opaque-data"));
        assert!(!body.contains("\"thinking\":\"   \""));
        assert!(body.contains("real reasoning"));
    }

    #[test]
    fn legacy_wireless_history_is_foreign() {
        let mut legacy = assistant(vec![], StopReason::Stop);
        legacy.wire = None;
        legacy.content = vec![AssistantContent::Thinking {
            thinking: "t".into(),
            signature: None,
        }];
        let out = project_replay(
            &[user("q"), Message::Assistant(legacy)],
            &route(WireApi::AnthropicMessages),
            ReplayProjection::NativeOrCollapse,
        )
        .unwrap();
        assert!(
            out.facts
                .losses
                .iter()
                .any(|l| matches!(l, ReplayLoss::DroppedThinkingBlocks { .. }))
        );
    }

    #[test]
    fn error_and_aborted_turns_omit_with_linked_results() {
        for stop_reason in [StopReason::Error, StopReason::Aborted] {
            let messages = vec![
                user("q"),
                Message::Assistant(assistant(vec![call("x", "a")], stop_reason)),
                not_executed_result("x", "a"),
                Message::Assistant(assistant(
                    vec![AssistantContent::Text {
                        text: "recovered".into(),
                        signature: None,
                    }],
                    StopReason::Stop,
                )),
            ];
            let out = project_replay(
                &messages,
                &route(WireApi::AnthropicMessages),
                ReplayProjection::NativeOrCollapse,
            )
            .unwrap();
            let body = serde_json::to_string(&out.messages).unwrap();
            assert!(
                !body.contains("tool_use"),
                "failed turn body omitted for {stop_reason:?}"
            );
            assert!(body.contains("recovered"));
            assert!(
                out.messages
                    .iter()
                    .all(|m| !matches!(m, Message::ToolResult(_)))
            );
            assert!(out
                .facts
                .losses
                .iter()
                .any(|l| matches!(l, ReplayLoss::OmittedFailedAssistant { stop_reason: sr, .. } if *sr == stop_reason)));
        }
    }

    #[test]
    fn length_turns_keep_expressible_pairs() {
        let messages = vec![
            user("q"),
            Message::Assistant(assistant(vec![call("x", "a")], StopReason::Length)),
            result("x", "a"),
        ];
        let out = project_replay(
            &messages,
            &route(WireApi::AnthropicMessages),
            ReplayProjection::NativeOrCollapse,
        )
        .unwrap();
        assert!(
            out.messages.iter().any(
                |m| matches!(m, Message::ToolResult(t) if t.tool_call_id == "x" && !t.is_error)
            )
        );
        assert!(out.facts.losses.is_empty());
    }

    #[test]
    fn malformed_proposals_split_by_wire_argument_shape() {
        let malformed = || AssistantContent::ToolCall {
            tool_call: ToolCall {
                id: "x".into(),
                name: "a".into(),
                arguments: "{\"broken".into(),
                namespace: None,
                arguments_error: Some("not a complete JSON object".into()),
                signature: None,
            },
        };
        // String-argument wires replay the raw text faithfully.
        let out = project_replay(
            &[
                user("q"),
                Message::Assistant(assistant(vec![malformed()], StopReason::ToolUse)),
                result("x", "a"),
            ],
            &route(WireApi::OpenAiCompletions),
            ReplayProjection::NativeOrCollapse,
        )
        .unwrap();
        let body = serde_json::to_string(&out.messages).unwrap();
        assert!(
            body.contains("broken"),
            "raw malformed text reaches the wire"
        );
        assert!(
            !body.contains("arguments\":\"{}\""),
            "no fabricated empty-object arguments"
        );

        // Object-argument wires replace the pair with an explicit failure
        // context; neither `{}` nor the raw proposal is fabricated onto
        // the wire, and the recorded result is consumed.
        let out = project_replay(
            &[
                user("q"),
                Message::Assistant(assistant(vec![malformed()], StopReason::ToolUse)),
                not_executed_result("x", "a"),
            ],
            &route(WireApi::AnthropicMessages),
            ReplayProjection::NativeOrCollapse,
        )
        .unwrap();
        let body = serde_json::to_string(&out.messages).unwrap();
        assert!(body.contains(MALFORMED_PROPOSAL_NOTE_PREFIX));
        assert!(!body.contains("{\"broken"));
        assert!(
            !out.messages
                .iter()
                .any(|m| matches!(m, Message::ToolResult(_)))
        );
        assert!(out
            .facts
            .losses
            .iter()
            .any(|l| matches!(l, ReplayLoss::MalformedFailureContext { tool_call_id } if tool_call_id == "x")));

        // A missing result for an unrepresentable call gets an unknown-effect
        // context rather than a fabricated structured call/result pair.
        let out = project_replay(
            &[
                user("q"),
                Message::Assistant(assistant(vec![malformed()], StopReason::ToolUse)),
                user("next"),
            ],
            &route(WireApi::AnthropicMessages),
            ReplayProjection::NativeOrCollapse,
        )
        .unwrap();
        assert!(
            !out.messages
                .iter()
                .any(|m| matches!(m, Message::ToolResult(_)))
        );
    }

    #[test]
    fn wire_ids_are_legalized_bijectively_and_synchronously() {
        let messages = vec![
            user("q"),
            Message::Assistant(assistant(
                vec![call("call|with|pipes and spaces!", "a")],
                StopReason::ToolUse,
            )),
            result("call|with|pipes and spaces!", "a"),
        ];
        let out = project_replay(
            &messages,
            &route(WireApi::AnthropicMessages),
            ReplayProjection::NativeOrCollapse,
        )
        .unwrap();
        let mut ids = out.messages.iter().filter_map(|m| match m {
            Message::Assistant(a) => a.content.iter().find_map(|c| match c {
                AssistantContent::ToolCall { tool_call } => Some(tool_call.id.clone()),
                _ => None,
            }),
            Message::ToolResult(t) => Some(t.tool_call_id.clone()),
            _ => None,
        });
        let (call_id, result_id) = (
            ids.next().expect("legalized call id"),
            ids.next().expect("legalized result id"),
        );
        // Both sides of the pair share the legalized mapping and satisfy
        // the wire charset.
        assert_eq!(call_id, result_id);
        assert!(
            call_id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        );
        assert!(call_id.len() <= 64);
        // Ordinary distinct originals choose different preferred spellings;
        // the request-local allocator also resolves actual collisions.
        let second = legalize_wire_id("call|with|pipes and spaces!x", Some((64, true)));
        assert_ne!(call_id, second);
        // Unconstrained wires pass IDs through untouched.
        assert_eq!(legalize_wire_id("call|x", None), "call|x");
        assert!(
            out.facts
                .losses
                .iter()
                .any(|l| matches!(l, ReplayLoss::WireIdRemap { .. }))
        );
    }

    #[test]
    fn image_downgrades_use_explicit_placeholders() {
        let image_user = Message::User(UserMessage {
            content: vec![
                InputContent::Text { text: "see".into() },
                InputContent::Image {
                    source: crate::message::ImageSource::Url {
                        url: "https://example.test/i.png".into(),
                    },
                    media_type: crate::message::MediaType::Png,
                },
                InputContent::Image {
                    source: crate::message::ImageSource::Url {
                        url: "https://example.test/j.png".into(),
                    },
                    media_type: crate::message::MediaType::Png,
                },
            ],
            timestamp_ms: 0,
        });
        let mut no_images = route(WireApi::OpenAiResponses);
        no_images.supports_images = false;
        let out = project_replay(
            std::slice::from_ref(&image_user),
            &no_images,
            ReplayProjection::NativeOrCollapse,
        )
        .unwrap();
        let body = serde_json::to_string(&out.messages).unwrap();
        assert!(body.contains(NON_VISION_USER_IMAGE_PLACEHOLDER));
        // One placeholder per run of images, not one per block.
        assert_eq!(body.matches(NON_VISION_USER_IMAGE_PLACEHOLDER).count(), 1);
        assert!(!body.contains("example.test"));

        // Image-capable routes keep the real image (URLs are passed
        // through, never downloaded).
        let out = project_replay(
            &[image_user],
            &route(WireApi::OpenAiResponses),
            ReplayProjection::NativeOrCollapse,
        )
        .unwrap();
        let body = serde_json::to_string(&out.messages).unwrap();
        assert!(body.contains("example.test"));
    }

    #[test]
    fn projection_is_deterministic_for_retries() {
        let messages = vec![
            user("q"),
            Message::Assistant(assistant(vec![call("x", "a")], StopReason::ToolUse)),
            user("next"),
        ];
        let route = route(WireApi::AnthropicMessages);
        let first = project_replay(&messages, &route, ReplayProjection::NativeOrCollapse).unwrap();
        let second = project_replay(&messages, &route, ReplayProjection::NativeOrCollapse).unwrap();
        assert_eq!(first, second);
    }

    #[test]
    fn wire_id_allocator_resolves_collision_chains_and_retains_reused_ids() {
        let original = format!("{}/", "a".repeat(80));
        let preferred = legalize_wire_id(&original, Some((64, true)));
        let next_collision = format!("{}_1", &preferred[..62]);
        let source_ids = [&original, &preferred, &next_collision];
        let mut messages = vec![
            user("q"),
            Message::Assistant(assistant(
                source_ids.iter().map(|id| call(id, "a")).collect(),
                StopReason::ToolUse,
            )),
        ];
        messages.extend(source_ids.iter().map(|id| result(id, "a")));
        messages.push(Message::Assistant(assistant(
            vec![call(&original, "a")],
            StopReason::ToolUse,
        )));
        messages.push(result(&original, "a"));
        let out = project_replay(
            &messages,
            &route(WireApi::AnthropicMessages),
            ReplayProjection::NativeOrCollapse,
        )
        .unwrap();
        let calls: Vec<_> = out
            .messages
            .iter()
            .filter_map(|message| match message {
                Message::Assistant(assistant) => {
                    Some(assistant.content.iter().filter_map(|block| match block {
                        AssistantContent::ToolCall { tool_call } => Some(tool_call.id.clone()),
                        _ => None,
                    }))
                }
                _ => None,
            })
            .flatten()
            .collect();
        let results: Vec<_> = out
            .messages
            .iter()
            .filter_map(|message| match message {
                Message::ToolResult(result) => Some(result.tool_call_id.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(calls, results);
        assert_eq!(calls.len(), 4);
        assert_eq!(
            calls[0], calls[3],
            "closed batches may reuse the same source ID"
        );
        assert_eq!(
            calls[..3]
                .iter()
                .collect::<std::collections::BTreeSet<_>>()
                .len(),
            3
        );
        assert!(calls.iter().all(|id| {
            id.len() <= 64
                && id
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        }));
    }

    #[test]
    fn assistant_message_wire_field_round_trips_and_defaults() {
        let mut a = assistant(vec![], StopReason::Stop);
        let json = serde_json::to_value(&a).unwrap();
        assert_eq!(json["wire"], json!("anthropic-messages"));
        a.wire = None;
        let legacy = json!({
            "content": [],
            "api": "Anthropic",
            "provider": "p",
            "model": "m",
            "response_model": null,
            "response_id": null,
            "usage": {
                "input_tokens": 0,
                "output_tokens": 0,
                "cache_read_tokens": 0,
                "cache_write_tokens": 0
            },
            "stop_reason": "stop",
            "error_message": null,
            "timestamp_ms": 0,
        });
        let parsed: AssistantMessage = serde_json::from_value(legacy).unwrap();
        assert_eq!(parsed.wire, None);
        let _ = a;
    }
}
