//! Provider-facing message types (S7.1).

use serde::{Deserialize, Serialize};

/// Deterministic failure marker prefixed to OpenAI-family tool-result text when
/// a provider wire format has no native tool-error field.
#[cfg(any(feature = "builtins", feature = "provider-protocol-common"))]
pub(crate) const TOOL_ERROR_MARKER: &str = "[tool_error] ";

pub(crate) const CODEX_END_TURN_DIAGNOSTIC: &str = "codex_end_turn";

#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "role")]
#[expect(
    clippy::large_enum_variant,
    reason = "Inline canonical messages preserve public construction and matching without a per-message allocation"
)]
pub enum Message {
    #[serde(rename = "user")]
    User(UserMessage),
    #[serde(rename = "system")]
    System(crate::types::transcript::SystemMessage),
    #[serde(rename = "assistant")]
    Assistant(AssistantMessage),
    #[serde(rename = "tool_result")]
    ToolResult(ToolResultMessage),
}

impl Message {
    pub(crate) fn has_input_image(&self) -> bool {
        match self {
            Self::User(user) => user
                .content
                .iter()
                .any(|content| matches!(content, InputContent::Image { .. })),
            Self::ToolResult(result) => result
                .content
                .iter()
                .any(|content| matches!(content, OutputContent::Image { .. })),
            _ => false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UserMessage {
    pub content: Vec<InputContent>,
    pub timestamp_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AssistantMessage {
    /// Known request projection facts; legacy and unformed setup state remain unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub projection: Option<crate::types::transcript::ProjectionFacts>,
    pub content: Vec<AssistantContent>,
    /// Response API family or exact custom API ID.
    pub api: crate::types::ApiKind,
    pub provider: String,
    pub model: String,
    /// Reported model override: `None` falls back to `model`; an empty string
    /// explicitly records that the provider did not report a model.
    pub response_model: Option<String>,
    /// Exact wire the turn was produced on (continuation provenance,
    /// AIR-010/RP-02). `None` marks legacy or synthesized records with
    /// unknown provenance: replay never treats them as same-identity
    /// (fail-closed; `ApiKind` alone cannot distinguish the
    /// Completions/Responses/Codex wires).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wire: Option<crate::types::model::WireApi>,
    pub response_id: Option<String>,
    pub usage: crate::types::usage::Usage,
    pub stop_reason: crate::types::usage::StopReason,
    /// Original provider termination fact, independent of the normalized stop
    /// reason. Absent when the provider did not report one or on old records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_stop_reason: Option<String>,
    pub error_message: Option<String>,
    pub timestamp_ms: i64,
    /// Message-level diagnostics, including constrained-sampling fallback
    /// and Codex's terminal `end_turn` signal. Historical messages default
    /// to an empty list.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<crate::types::usage::AssistantDiagnostic>,
    /// Monotonic adapter response-stream duration (AIR-061): measured from
    /// response-stream first poll/activation to terminal. `None` when
    /// not measured (setup failures before activation, older records);
    /// forwarding and serialization retain known values without recomputation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// Wire-native effort this reply ran under (task 20.37, P20-S37):
    /// stamped only when the wire replays the thinking level as mid-
    /// conversation effort items; replay re-emits it before this turn's
    /// items. `None` on wires without that mechanism.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_thinking_level: Option<String>,
    /// Deferred-response handle for a pending submission (task 20.50,
    /// AIR-043): present exactly when `stop_reason` is `Deferred`. The
    /// handle is source-owned identity plus provider advice and never
    /// carries a credential.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deferred: Option<Box<crate::types::deferred::DeferredHandle>>,
}

impl AssistantMessage {
    /// Replace the execution's private progress snapshot, reusing buffers for
    /// successive deltas. Each delivered event still owns its full snapshot.
    pub(crate) fn update_progress_from(&mut self, source: &Self) {
        let Self {
            projection,
            content,
            api,
            provider,
            model,
            response_model,
            wire,
            response_id,
            usage,
            stop_reason,
            raw_stop_reason,
            error_message,
            timestamp_ms,
            diagnostics,
            duration_ms,
            provider_thinking_level,
            deferred,
        } = source;
        if self.projection != *projection {
            self.projection.clone_from(projection);
        }
        if self.api != *api {
            self.api = api.clone();
        }
        self.provider.clone_from(provider);
        self.model.clone_from(model);
        self.response_model.clone_from(response_model);
        self.wire = *wire;
        self.response_id.clone_from(response_id);
        self.usage.clone_from(usage);
        self.stop_reason = *stop_reason;
        self.raw_stop_reason.clone_from(raw_stop_reason);
        self.error_message.clone_from(error_message);
        self.timestamp_ms = *timestamp_ms;
        self.diagnostics.clone_from(diagnostics);
        self.duration_ms = *duration_ms;
        self.provider_thinking_level
            .clone_from(provider_thinking_level);
        self.deferred.clone_from(deferred);

        self.content.truncate(content.len());
        for (stored, next) in self.content.iter_mut().zip(content) {
            stored.update_progress_from(next);
        }
        self.content
            .extend_from_slice(&content[self.content.len()..]);
    }

    /// Codex's reported terminal `end_turn` signal for diagnostics.
    ///
    /// Preserves both boolean values. Returns `None` when absent.
    /// Use `stop_reason` to determine the call outcome.
    pub fn end_turn(&self) -> Option<bool> {
        self.diagnostics
            .iter()
            .find(|diagnostic| diagnostic.kind == CODEX_END_TURN_DIAGNOSTIC)
            .and_then(|diagnostic| diagnostic.reason.parse().ok())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolResultMessage {
    pub tool_call_id: String,
    pub tool_name: String,
    pub content: Vec<OutputContent>,
    pub details: Option<serde_json::Value>,
    pub is_error: bool,
    /// Known non-execution recorded by the caller's trusted execution boundary.
    /// Absence leaves execution effects unknown; neither `is_error` nor result
    /// text establishes this fact. This record grants no execution permission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_executed: Option<ToolNotExecutedReason>,
    #[serde(default)]
    pub truncated: bool,
    pub timestamp_ms: i64,
}

/// Closed reasons a trusted caller may record before a tool has launched.
/// These facts survive canonical serialization and never originate in model text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolNotExecutedReason {
    InvalidJson,
    NonObjectArguments,
    SchemaValidationFailed,
    OutputLimit,
    InterruptedBeforeExecution,
    NotActive,
}

/// Supported image media types for user-supplied images.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MediaType {
    #[serde(rename = "image/png")]
    Png,
    #[serde(rename = "image/jpeg")]
    Jpeg,
    #[serde(rename = "image/gif")]
    Gif,
    #[serde(rename = "image/webp")]
    WebP,
}

impl MediaType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Gif => "image/gif",
            Self::WebP => "image/webp",
        }
    }
}

/// Source of image data: URL reference, base64-encoded string, or raw bytes.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ImageSource {
    #[serde(rename = "url")]
    Url { url: String },
    #[serde(rename = "base64")]
    Base64 { data: String },
    #[serde(rename = "bytes")]
    Bytes { data: Vec<u8> },
}

// ---------------------------------------------------------------------------
// Visible text extraction (task 20.53.1, P20-S53-1)
//
// Extract and join visible text in exact block order,
// joined by newlines. Everything else — images, thinking in both forms, tool
// calls — is not visible text and never leaks into the rendered string.
// These helpers are read-only: they borrow content and never mutate it.

/// Extract and join the visible text of user-message content blocks, in
/// block order, separated by single newlines. Images contribute nothing.
pub fn content_text(content: &[InputContent]) -> String {
    content
        .iter()
        .filter_map(|block| match block {
            InputContent::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Extract and join the visible text of assistant-message content blocks,
/// in block order, separated by single newlines. Thinking (plain and
/// redacted) and tool calls are never exposed by this rendering.
pub fn assistant_content_text(content: &[AssistantContent]) -> String {
    content
        .iter()
        .filter_map(|block| match block {
            AssistantContent::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Extract and join the visible text of tool-result content blocks, in
/// block order, separated by single newlines. Images contribute nothing.
pub fn output_content_text(content: &[OutputContent]) -> String {
    content
        .iter()
        .filter_map(|block| match block {
            OutputContent::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum InputContent {
    #[serde(rename = "text")]
    Text { text: String },
    #[serde(rename = "image")]
    Image {
        source: ImageSource,
        media_type: MediaType,
    },
}

#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum AssistantContent {
    #[serde(rename = "text")]
    Text {
        text: String,
        /// Opaque replay metadata for a text block, such as a Gemini thought
        /// signature or a Codex item ID and phase. Retain it with the block.
        /// Native replay uses it only with the same wire, provider and model.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    #[serde(rename = "thinking")]
    Thinking {
        thinking: String,
        /// Opaque provider signature; preserve with the original thinking text.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    /// Encrypted reasoning retained for continuation, never display text.
    #[serde(rename = "redacted_thinking")]
    RedactedThinking { data: String },
    #[serde(rename = "tool_call")]
    ToolCall { tool_call: ToolCall },
}

impl AssistantContent {
    fn update_progress_from(&mut self, source: &Self) {
        match (self, source) {
            (
                Self::Text { text, signature },
                Self::Text {
                    text: next,
                    signature: next_signature,
                },
            )
            | (
                Self::Thinking {
                    thinking: text,
                    signature,
                },
                Self::Thinking {
                    thinking: next,
                    signature: next_signature,
                },
            ) => {
                text.clone_from(next);
                signature.clone_from(next_signature);
            }
            (Self::ToolCall { tool_call }, Self::ToolCall { tool_call: next }) => {
                let ToolCall {
                    id,
                    name,
                    arguments,
                    namespace,
                    arguments_error,
                    signature,
                } = next;
                tool_call.id.clone_from(id);
                tool_call.name.clone_from(name);
                tool_call.arguments.clone_from(arguments);
                tool_call.namespace.clone_from(namespace);
                tool_call.arguments_error.clone_from(arguments_error);
                tool_call.signature.clone_from(signature);
            }
            (stored, next) => stored.clone_from(next),
        }
    }
}

#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum OutputContent {
    #[serde(rename = "text")]
    Text { text: String },
    #[serde(rename = "image")]
    Image {
        source: ImageSource,
        media_type: MediaType,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
    /// Provider namespace carried with the call for transcript replay. Local
    /// registry lookup and authorization still bind the executable tool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    /// Final-parse outcome for textual tool arguments (AIR-048).
    ///
    /// `None` means `arguments` finalized as a complete JSON object (the
    /// wire-raw text when it already parsed, `{}` for empty input, or the
    /// escape-repaired text when only invalid escapes were repaired). Some
    /// marks the final text as malformed or non-object: `arguments` keeps the
    /// owned raw model-sent text and the call must not be executed as a
    /// partial-prefix success. Provisional streaming deltas never set this
    /// field. Historical records without the field deserialize as `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments_error: Option<String>,
    /// Opaque provider thought signature for this call (task 20.40, Gemini
    /// thought signatures): replay echoes it on the functionCall part for
    /// same-provider/same-model history only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
}

impl ToolCall {
    /// Finalize textual tool arguments on the five text-argument wire sites
    /// (Anthropic, Bedrock, Mistral, Chat and shared Responses; AIR-048).
    ///
    /// Returns `(arguments, arguments_error)`: empty input finalizes to `{}`
    /// without an error; a complete JSON object keeps its owned raw text;
    /// complete objects with invalid escapes or raw control characters in
    /// strings are repaired without truncating later fields; any other final
    /// text (incomplete, non-object) keeps the owned raw text and carries a
    /// redacted-safe `arguments_error`, never a partial-prefix success.
    pub(crate) fn finalize_text_arguments(raw: String) -> (String, Option<String>) {
        const NOT_AN_OBJECT: &str = "final tool arguments were not a complete JSON object";
        if crate::schema::ecma_number::js_trim(&raw).is_empty() {
            return ("{}".to_owned(), None);
        }
        if serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&raw).is_ok() {
            return (raw, None);
        }
        let repaired = repair_json(&raw);
        if serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&repaired).is_ok() {
            return (repaired, None);
        }
        (raw, Some(NOT_AN_OBJECT.to_owned()))
    }
}

/// Finalize the complete arguments text of a finished tool call under the
/// public AIR-048 contract (task 20.53.2; delegates to the wire-shared
/// `ToolCall::finalize_text_arguments`).
///
/// Returns `(arguments, arguments_error)`: empty input finalizes to `{}`
/// without an error; a complete JSON object keeps its owned raw text;
/// complete objects with invalid escapes or control characters in strings
/// return repaired text; any other final text keeps the owned raw text and
/// carries a redacted-safe `arguments_error` that never echoes model-sent text.
/// The final result is authoritative: a streaming display parse never
/// overrides it.
pub fn finalize_tool_arguments(raw: String) -> (String, Option<String>) {
    ToolCall::finalize_text_arguments(raw)
}

// ---------------------------------------------------------------------------
// Public JSON repair and partial-parse utilities (task 20.53.2, P20-S53-2)

const VALID_JSON_ESCAPES: [char; 8] = ['"', '\\', '/', 'b', 'f', 'n', 'r', 't'];

fn is_json_control_character(ch: char) -> bool {
    (ch as u32) <= 0x1f
}

fn escape_json_control_character(ch: char) -> String {
    match ch {
        '\u{08}' => "\\b".to_owned(),
        '\u{0c}' => "\\f".to_owned(),
        '\n' => "\\n".to_owned(),
        '\r' => "\\r".to_owned(),
        '\t' => "\\t".to_owned(),
        ch => format!("\\u{:04x}", ch as u32),
    }
}

/// Repair malformed JSON string literals (pinned `repairJson`).
///
/// Inside string literals only: raw control characters become valid JSON
/// escapes (`\b`/`\f`/`\n`/`\r`/`\t` or `\u00xx`), a backslash before an
/// invalid escape character is doubled so the model-sent text stays
/// literal, `\u` without four hex digits keeps that treatment, legal
/// escapes (including `\uXXXX`) pass through untouched, and a trailing
/// backslash stays literal. Outside strings the input is copied verbatim.
/// The result is repaired text, not a parse result: callers decide whether
/// it now parses.
pub fn repair_json(raw: &str) -> String {
    let chars: Vec<char> = raw.chars().collect();
    let mut repaired = String::with_capacity(raw.len());
    let mut in_string = false;
    let mut index = 0;
    while index < chars.len() {
        let ch = chars[index];
        if !in_string {
            repaired.push(ch);
            if ch == '"' {
                in_string = true;
            }
            index += 1;
            continue;
        }
        if ch == '"' {
            repaired.push(ch);
            in_string = false;
            index += 1;
            continue;
        }
        if ch == '\\' {
            match chars.get(index + 1) {
                None => {
                    repaired.push_str("\\\\");
                    index += 1;
                }
                Some(&'u') => {
                    let hex: String = chars[index + 2..].iter().take(4).collect();
                    if hex.chars().count() == 4 && hex.chars().all(|c| c.is_ascii_hexdigit()) {
                        repaired.push_str("\\u");
                        repaired.push_str(&hex);
                        index += 6;
                    } else {
                        repaired.push_str("\\\\");
                        index += 1;
                    }
                }
                Some(&next) if VALID_JSON_ESCAPES.contains(&next) => {
                    repaired.push('\\');
                    repaired.push(next);
                    index += 2;
                }
                Some(_) => {
                    repaired.push_str("\\\\");
                    index += 1;
                }
            }
            continue;
        }
        if is_json_control_character(ch) {
            repaired.push_str(&escape_json_control_character(ch));
        } else {
            repaired.push(ch);
        }
        index += 1;
    }
    repaired
}

/// Parse potentially incomplete streaming JSON for display (pinned
/// `parseStreamingJson` cascade, exact order).
///
/// 1. Empty or whitespace input returns an empty object.
/// 2. A complete document parses (after escape repair) and is
///    authoritative.
/// 3. The trimmed raw text completes as a partial prefix. An unfinished
///    string or container can contribute a value. Object members with no
///    value and incomplete fractions are omitted.
/// 4. The repaired text completes as a partial prefix.
/// 5. Otherwise the result is a valid empty object.
///
/// This is a display-only projection: it never fails and never serves as a
/// final-parse authority; `finalize_tool_arguments` owns final results.
pub fn parse_streaming_json(partial: &str) -> serde_json::Value {
    if crate::schema::ecma_number::js_trim(partial).is_empty() {
        return serde_json::Value::Object(serde_json::Map::new());
    }
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(partial) {
        return value;
    }
    let repaired = repair_json(partial);
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(&repaired) {
        return value;
    }
    complete_partial_json(partial)
        .or_else(|| complete_partial_json(&repaired))
        .filter(|value| !value.is_null())
        .unwrap_or(serde_json::Value::Object(serde_json::Map::new()))
}

/// Which grammatical slot the innermost open container expects next.
#[derive(Clone, Copy, PartialEq)]
enum JsonSlot {
    /// Object: a key string.
    Key,
    /// Object: the colon after a closed key string.
    Colon,
    /// Object or array: a value or element.
    Value,
    /// A complete member/element was just flushed (comma or close next).
    After,
}

/// Complete the visible prefix and parse it.
/// Returns `None` when even the completed text is not valid JSON.
fn complete_partial_json(partial: &str) -> Option<serde_json::Value> {
    let partial = crate::schema::ecma_number::js_trim(partial);
    if partial.starts_with(|ch: char| ch == '-' || ch.is_ascii_digit()) {
        return serde_json::from_str(&fix_dangling_token(partial)?).ok();
    }
    let mut completed = String::with_capacity(partial.len() + 8);
    // Last offset at which this member/element can be left out.
    let mut stack: Vec<(char, JsonSlot, usize)> = Vec::new();
    let mut in_string = false;
    let mut escaped = false;
    let mut string_start = 0;
    let mut last_escape = None;
    let mut token = String::new();
    let mut top_level_done = false;

    /// A closed string is either a dangling key (colon expected next) or a
    /// completed value/member (comma or close expected next).
    fn close_string_slot(stack: &mut [(char, JsonSlot, usize)]) {
        if let Some((_, slot, _)) = stack.last_mut() {
            *slot = if *slot == JsonSlot::Key {
                JsonSlot::Colon
            } else {
                JsonSlot::After
            };
        }
    }

    fn flush_token(
        out: &mut String,
        token: &mut String,
        stack: &mut [(char, JsonSlot, usize)],
        at_eof: bool,
    ) -> bool {
        if token.is_empty() {
            return true;
        }
        let valid = if at_eof {
            if let Some(fixed) = fix_dangling_token(token) {
                out.push_str(&fixed);
                true
            } else {
                false
            }
        } else if serde_json::from_str::<serde_json::Value>(token).is_ok() {
            out.push_str(token);
            true
        } else {
            false
        };
        token.clear();
        if valid && let Some((_, slot, _)) = stack.last_mut() {
            *slot = JsonSlot::After;
        }
        valid
    }

    for ch in partial.chars() {
        if top_level_done {
            break;
        }
        if in_string {
            completed.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
                last_escape = Some(completed.len() - 1);
            } else if ch == '"' {
                if last_escape.is_some()
                    && serde_json::from_str::<String>(&completed[string_start..]).is_err()
                {
                    completed.truncate(string_start);
                    in_string = false;
                    break;
                }
                in_string = false;
                close_string_slot(&mut stack);
                if stack.is_empty() {
                    top_level_done = true;
                }
            }
            continue;
        }
        if (matches!(ch, '"' | '{' | '[' | '}' | ']' | ',' | ':') || ch.is_whitespace())
            && !flush_token(&mut completed, &mut token, &mut stack, false)
        {
            break;
        }
        match ch {
            '"' => {
                string_start = completed.len();
                last_escape = None;
                completed.push(ch);
                in_string = true;
            }
            '{' => {
                completed.push(ch);
                if let Some((_, slot, _)) = stack.last_mut() {
                    *slot = JsonSlot::After;
                }
                stack.push(('{', JsonSlot::Key, completed.len()));
            }
            '[' => {
                completed.push(ch);
                if let Some((_, slot, _)) = stack.last_mut() {
                    *slot = JsonSlot::After;
                }
                stack.push(('[', JsonSlot::Value, completed.len()));
            }
            '}' | ']' => {
                completed.push(ch);
                if stack.pop().is_some() && !stack.is_empty() {
                    if let Some((_, slot, _)) = stack.last_mut() {
                        *slot = JsonSlot::After;
                    }
                } else {
                    top_level_done = true;
                }
            }
            ',' => {
                let member_start = completed.len();
                completed.push(ch);
                if let Some((container, slot, start)) = stack.last_mut() {
                    *start = member_start;
                    *slot = if *container == '{' {
                        JsonSlot::Key
                    } else {
                        JsonSlot::Value
                    };
                }
            }
            ':' => {
                completed.push(ch);
                if let Some((container, slot, _)) = stack.last_mut()
                    && *container == '{'
                {
                    *slot = JsonSlot::Value;
                }
            }
            ch if ch.is_whitespace() => {
                completed.push(ch);
            }
            ch => token.push(ch),
        }
    }

    flush_token(&mut completed, &mut token, &mut stack, true);
    if in_string {
        completed.push('"');
        // partial-json discards an unfinished escape before attempting a
        // repaired prefix. A complete repaired document still wins above.
        if let Some(slash) = last_escape
            && serde_json::from_str::<String>(&completed[string_start..]).is_err()
        {
            completed.truncate(slash);
            completed.push('"');
        }
        close_string_slot(&mut stack);
    }
    while let Some((container, slot, member_start)) = stack.pop() {
        if slot != JsonSlot::After {
            completed.truncate(member_start);
        }
        completed.push(if container == '{' { '}' } else { ']' });
    }
    serde_json::from_str(&completed).ok()
}

/// Fix a dangling trailing bare token: a valid JSON number passes through
/// (with an unfinished exponent omitted), a prefix of a JSON
/// literal completes to the literal, anything else is dropped.
fn fix_dangling_token(token: &str) -> Option<String> {
    for literal in ["true", "false", "null"] {
        if !token.is_empty() && literal.starts_with(token) {
            return Some(literal.to_owned());
        }
    }
    if serde_json::from_str::<serde_json::Number>(token).is_ok() {
        return Some(token.to_owned());
    }
    let exponent = token.rfind('e')?;
    let (mantissa, tail) = token.split_at(exponent);
    (matches!(tail.as_bytes(), [b'e'] | [b'e', b'+' | b'-'])
        && serde_json::from_str::<serde_json::Number>(mantissa).is_ok())
    .then(|| mantissa.to_owned())
}

/// Build a portable string-enum JSON Schema for tool parameters (pinned
/// `StringEnum`; task 20.53.2, P20-S53-2).
///
/// Emits `{"type": "string", "enum": [...]}` plus optional `description`
/// and `default` members (empty strings are omitted, mirroring the pinned
/// truthiness check). The shape is deliberately portable: providers such
/// as Google's API do not support `anyOf`/`const` patterns, and no TypeBox
/// symbols or JavaScript ABI leak into the value - it is a plain
/// `serde_json::Value` ready for `ToolDef::input_schema`.
pub fn string_enum(
    values: &[&str],
    description: Option<&str>,
    default: Option<&str>,
) -> serde_json::Value {
    let mut schema = serde_json::Map::new();
    schema.insert(
        "type".to_owned(),
        serde_json::Value::String("string".to_owned()),
    );
    schema.insert(
        "enum".to_owned(),
        serde_json::Value::Array(
            values
                .iter()
                .map(|value| serde_json::Value::String((*value).to_owned()))
                .collect(),
        ),
    );
    if let Some(text) = description.filter(|text| !text.is_empty()) {
        schema.insert(
            "description".to_owned(),
            serde_json::Value::String(text.to_owned()),
        );
    }
    if let Some(text) = default.filter(|text| !text.is_empty()) {
        schema.insert(
            "default".to_owned(),
            serde_json::Value::String(text.to_owned()),
        );
    }
    serde_json::Value::Object(schema)
}

// ---------------------------------------------------------------------------
// Public context-overflow and recoverable-Length predicates.

/// The case-insensitive provider patterns used by [is_context_overflow], in
/// diagnostic evaluation order. This slice excludes the rate-limit vetoes and
/// the Cerebras-specific bodyless fallback. Use [regex::Regex::is_match] to
/// inspect an individual pattern.
pub fn get_overflow_patterns() -> &'static [regex::Regex] {
    static PATTERNS: std::sync::OnceLock<Vec<regex::Regex>> = std::sync::OnceLock::new();
    PATTERNS.get_or_init(|| {
        [
            r"prompt (?:is )?too long",               // Anthropic, z.ai
            r"prompt exceeds max length",             // z.ai CN endpoint
            r"\brequest_too_large\b",                 // Anthropic request size
            r"input is too long for requested model", // Bedrock
            r"exceeds the context window",            // OpenAI
            r"exceeds (?:the )?(?:model'?s )?maximum context length(?: of [\d,]+ tokens?|\s*\([\d,]+\))", // LiteLLM proxies
            r"context window exceeded", // LiteLLM pre-call check
            r"input token count(?u:[^\r\n\u{2028}\u{2029}])*exceeds the maximum", // Gemini
            r"maximum prompt length is \d+", // xAI
            r"reduce the length of the messages", // Groq
            r"maximum context length is \d+ tokens", // OpenRouter
            r"exceeds (?:the )?maximum allowed input length of [\d,]+ tokens?", // OpenRouter/Poolside
            r"input \(\d+ tokens\) is longer than the model'?s context length \(\d+ tokens\)", // Together AI
            r"exceeds the limit of \d+",           // GitHub Copilot
            r"exceeds the available context size", // llama.cpp
            r"greater than the context length",    // LM Studio
            r"context window exceeds limit",       // MiniMax
            r"exceeded model token limit",         // Kimi For Coding
            r"too large for model with \d+ maximum context length", // Mistral
            r"prompt has [\d,]+ tokens?, but the configured context size is [\d,]+ tokens?", // DS4
            r"model_context_window_exceeded",      // z.ai finish reason
            r"prompt too long; exceeded (?:max )?context length", // Ollama
            r"range of input length should be",    // DashScope/Qwen
            r"context[_ ]length[_ ]exceeded",
            r"too many tokens",
            r"token limit exceeded",
            r"^(?:[\w -]+ API error \(413\):|413(?:\s|:|$))",
        ]
        .into_iter()
        .map(compile_overflow_pattern)
        .collect()
    })
}

fn compile_overflow_pattern(pattern: &str) -> regex::Regex {
    // Pi's non-Unicode JavaScript regexes use ASCII words, digits and case
    // folding. Its whitespace class includes BOM and excludes NEL.
    let pattern = pattern.replace(r"\s", r"(?u:[\s\u{FEFF}--\u{0085}])");
    regex::RegexBuilder::new(&pattern)
        .unicode(false)
        .case_insensitive(true)
        .build()
        .expect("pinned overflow pattern")
}

/// Rate-limit and service diagnostics veto an otherwise positive pattern.
fn non_context_overflow_pattern() -> &'static regex::Regex {
    static PATTERN: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    PATTERN.get_or_init(|| {
        compile_overflow_pattern(
            r"^(Throttling error|Service unavailable):|rate limit|too many requests",
        )
    })
}

fn cerebras_bodyless_overflow_pattern() -> &'static regex::Regex {
    static PATTERN: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    PATTERN
        .get_or_init(|| compile_overflow_pattern(r"^4(?:00|13)\s*(?:status code)?\s*\(no body\)"))
}

/// Check whether an assistant message represents a context overflow error
/// (pinned `isContextOverflow`; task 20.53.3, P20-S53-3).
///
/// Three cases, in pinned order:
///
/// 1. Error-based overflow: `stop_reason` is
///    [`crate::types::usage::StopReason::Error`] with an
///    `error_message` matching a provider overflow pattern, including
///    LiteLLM's `context window exceeded` and leading HTTP 413 statuses.
///    The 413 rule accepts `413` followed by whitespace, `:` or the end
///    of the string, and `<provider> API error (413):` prefixes.
///    Throttling and rate-limit diagnostics take precedence. The Cerebras
///    fallback also recognizes that provider's bodyless 400/413 forms.
/// 2. Silent overflow: a `Stop` message whose known usage
///    (`usage.reported`) reports `input_tokens + cache_read_tokens` above the
///    context window.
/// 3. Length-stop overflow: a `Length` message with known zero
///    `output_tokens` whose input plus cache read fills at least 99% of the
///    context window.
///
/// A `context_window` of `None` or `Some(0)` disables the usage-based cases
/// (the source treats a zero window as absent); unknown usage
/// (`usage.reported == false`) is never converted to zero tokens. This is a
/// pure predicate: it never invokes compaction or retry policy.
pub fn is_context_overflow(message: &AssistantMessage, context_window: Option<u64>) -> bool {
    if message.stop_reason == crate::types::usage::StopReason::Error
        && let Some(error_message) = &message.error_message
        && is_context_overflow_error(&message.provider, error_message)
    {
        return true;
    }
    let Some(window) = context_window.filter(|window| *window > 0) else {
        return false;
    };
    if !message.usage.reported {
        return false;
    }
    let input_tokens =
        u64::from(message.usage.input_tokens) + u64::from(message.usage.cache_read_tokens);
    match message.stop_reason {
        crate::types::usage::StopReason::Stop => input_tokens > window,
        crate::types::usage::StopReason::Length if message.usage.output_tokens == 0 => {
            u128::from(input_tokens) * 100 >= u128::from(window) * 99
        }
        _ => false,
    }
}

pub(crate) fn is_context_overflow_error(provider: &str, error_message: &str) -> bool {
    !is_context_overflow_veto(error_message)
        && (get_overflow_patterns()
            .iter()
            .any(|pattern| pattern.is_match(error_message))
            || (provider == "cerebras"
                && cerebras_bodyless_overflow_pattern().is_match(error_message)))
}

pub(crate) fn is_context_overflow_veto(error_message: &str) -> bool {
    non_context_overflow_pattern().is_match(error_message)
}

/// Check whether a length stop ended below the caller's or model's intended
/// output limit (pinned `isRecoverableLength`; task 20.53.3, P20-S53-3).
///
/// True when the message stopped for
/// [`crate::types::usage::StopReason::Length`],
/// `desired_max_output` is the original positive limit before any
/// context-based clamping, and known usage (`usage.reported`) produced fewer
/// output tokens than that limit - the response may have been caused by
/// context pressure or provider-side truncation, so a caller may make one
/// bounded compact-and-retry attempt. Unknown usage is never converted to
/// zero tokens; this is a pure predicate that never invokes retry policy.
pub fn is_recoverable_length(message: &AssistantMessage, desired_max_output: u64) -> bool {
    message.stop_reason == crate::types::usage::StopReason::Length
        && desired_max_output > 0
        && message.usage.reported
        && u64::from(message.usage.output_tokens) < desired_max_output
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolDef {
    pub name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
    /// Per-tool constrained-sampling intent (task 20.11, AIR-040):
    /// `json_schema` prefer/require or grammar variants. `None` (the
    /// default and the historical shape) never selects constrained
    /// sampling. Adapters resolve it at body-build time; the trusted
    /// `input_schema` is never mutated by the strict projection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub constrained_sampling: Option<crate::types::tools::ConstrainedSampling>,
}

#[cfg(test)]
mod tool_argument_tests {
    use super::{AssistantContent, ToolCall};

    fn json_object(text: &str) -> serde_json::Map<String, serde_json::Value> {
        serde_json::from_str(text).expect("finalized arguments parse as a JSON object")
    }

    #[test]
    fn tool_progress_reuses_the_argument_buffer_and_replaces_all_fields() {
        let mut stored = AssistantContent::ToolCall {
            tool_call: ToolCall {
                id: "previous".into(),
                name: "replace".into(),
                arguments: "x".repeat(128),
                namespace: None,
                arguments_error: Some("previous parse failure".into()),
                signature: None,
            },
        };
        let buffer = match &stored {
            AssistantContent::ToolCall { tool_call } => tool_call.arguments.as_ptr(),
            _ => unreachable!(),
        };
        let next = AssistantContent::ToolCall {
            tool_call: ToolCall {
                id: "next".into(),
                name: "write".into(),
                arguments: "different prefix".into(),
                namespace: Some("local".into()),
                arguments_error: None,
                signature: Some("opaque".into()),
            },
        };
        stored.update_progress_from(&next);
        assert_eq!(stored, next);
        let AssistantContent::ToolCall { tool_call } = &stored else {
            unreachable!()
        };
        assert_eq!(tool_call.arguments.as_ptr(), buffer);
    }

    #[test]
    fn empty_input_finalizes_to_an_empty_object_without_error() {
        for raw in ["", " ", "\n\t"] {
            let (arguments, error) = ToolCall::finalize_text_arguments(raw.to_owned());
            assert_eq!(arguments, "{}");
            assert!(error.is_none(), "raw={raw:?}");
        }
    }

    #[test]
    fn complete_object_keeps_owned_raw_text() {
        let raw = r#"{"path":"/tmp/x","n":2}"#;
        let (arguments, error) = ToolCall::finalize_text_arguments(raw.to_owned());
        assert_eq!(arguments, raw);
        assert!(error.is_none());
        let parsed = json_object(&arguments);
        assert_eq!(parsed["path"], "/tmp/x");
    }

    #[test]
    fn invalid_escapes_are_repaired_with_literal_text_and_later_fields() {
        let raw = r#"{"cmd":"\usepackage{x}","n":2}"#;
        let (arguments, error) = ToolCall::finalize_text_arguments(raw.to_owned());
        assert!(error.is_none(), "arguments={arguments}");
        let parsed = json_object(&arguments);
        assert_eq!(parsed["cmd"], r#"\usepackage{x}"#);
        assert_eq!(parsed["n"], 2, "later fields are not dropped");
    }

    #[test]
    fn invalid_unicode_escape_without_hex_digits_is_repaired() {
        // `\u007` has only three hex digits: not a valid JSON escape.
        let raw = r#"{"s":"\u007x","n":1}"#;
        let (arguments, error) = ToolCall::finalize_text_arguments(raw.to_owned());
        assert!(error.is_none());
        let parsed = json_object(&arguments);
        assert_eq!(parsed["s"], r#"\u007x"#);
    }

    #[test]
    fn valid_unicode_escape_survives_repair_path() {
        let raw = "{\"s\":\"\\u0041\",\"n\":1}";
        let (arguments, error) = ToolCall::finalize_text_arguments(raw.to_owned());
        assert_eq!(arguments, raw);
        assert!(error.is_none());
        let parsed = json_object(&arguments);
        assert_eq!(parsed["s"], "A");
    }

    #[test]
    fn incomplete_final_input_keeps_raw_and_marks_error() {
        for raw in [r#"{"path": "trunc"#, r#"{"a": "#, "{\"a\": \"b\",}"] {
            let (arguments, error) = ToolCall::finalize_text_arguments(raw.to_owned());
            assert_eq!(arguments, raw, "owned raw is kept");
            assert_eq!(
                error.as_deref(),
                Some("final tool arguments were not a complete JSON object"),
                "raw={raw:?}"
            );
        }
    }

    #[test]
    fn non_object_final_input_keeps_raw_and_marks_error() {
        for raw in ["[1,2]", "\"text\"", "5", "null", "true"] {
            let (arguments, error) = ToolCall::finalize_text_arguments(raw.to_owned());
            assert_eq!(arguments, raw);
            assert!(error.is_some(), "raw={raw:?}");
        }
    }

    #[test]
    fn arguments_error_round_trips_and_stays_absent_when_none() {
        let call = ToolCall {
            id: "t1".into(),
            name: "read".into(),
            arguments: r#"{"path": "trunc"#.into(),
            namespace: None,
            arguments_error: Some("final tool arguments were not a complete JSON object".into()),
            signature: None,
        };
        let value = serde_json::to_value(&call).unwrap();
        assert_eq!(
            value["arguments_error"],
            "final tool arguments were not a complete JSON object"
        );
        let back: ToolCall = serde_json::from_value(value).unwrap();
        assert_eq!(back, call);

        let clean = ToolCall {
            id: "t2".into(),
            name: "read".into(),
            arguments: "{}".into(),
            namespace: None,
            arguments_error: None,
            signature: None,
        };
        let value = serde_json::to_value(&clean).unwrap();
        assert!(value.get("arguments_error").is_none());
        // Historical records without the field keep deserializing.
        let legacy = serde_json::json!({
            "id": "t3",
            "name": "read",
            "arguments": "{\"a\":1}",
        });
        let back: ToolCall = serde_json::from_value(legacy).unwrap();
        assert_eq!(back.arguments_error, None);
    }
}
