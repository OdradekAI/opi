# Validate tools, replay context, and inspect requests

[简体中文](utilities.zh.md) · [SDK quick start](../README.md#quick-start)

## Validate final tool arguments

Compile the active tool's trusted JSON Schema with `schema::compile_tool_schema` at
registration. For a UI preview, keep a `ToolCallArgumentsStream` for each
`content_index` and append the corresponding `ToolCallDelta` fragments.
Call `snapshot()` when rendering. A snapshot can be incomplete or lag behind
the raw text. Wait for successful chat completion before considering tools
for execution.

`message::parse_streaming_json` previews a single accumulated prefix for
display. It omits members before their value arrives and trims a truncated
string's trailing whitespace. `ToolCallArgumentsStream` retains those
spaces in its preview and keeps raw fragments for final parsing.

Use `streaming_json::StreamingJsonParser` when your display applies updates by
path. Keep one parser per tool content index. Each `append` returns ordered
`JsonChange::Set` and `JsonChange::Append` operations. The path contains
member keys and zero-based array indices. An empty path addresses the root.
Numbers and literals emit a change when a delimiter completes the token.
Containers at depth 32 emit a final subtree when they close. Escaped Unicode
surrogate pairs emit characters when complete. The parser publishes finite
JSON numbers and limits materialized values to 128 nested containers.

Reading a delta's complete `ToolCallDeltaPartial` expands every tool's argument
prefix into the event-time message. Reading complete previews at every delta
copies the growing prefixes repeatedly. For a display that refreshes every
delta, apply the parser's path changes to its existing argument values.
If a consumer needs a full message after transforming its tool arguments,
reuse a `stream::ToolCallArgumentMapper` across the response. It applies the
same transformation to new argument previews and reuses unchanged ones.
Use `map_into` to overwrite a message you already own and reuse its buffers.
Use `map_argument(partial, index)` when only one tool slot is needed.
Set `with_string_field_transform(|key, text, unchanged| ...)` to inspect the decoded property name and text
of Responses grammar previews before they are delivered. Return `None` to keep
the preview. The third argument counts UTF-8 bytes already accepted for this field.
Zero requests a full check. Return `Some(value)` to replace its field value. Other previews use the
original JSON transform.
Responses uses the same content indices for interleaved function and grammar
tools. A grammar delta carries escaped JSON for the tool's declared input
property. The event-time preview is a valid object even before the grammar
input closes. The final tool call carries the complete input in that property.

On `StopReason::ToolUse`, validate each final `ToolCall` against the tools
active for that request. Pass the normalized object to your handler only
after validation. The app still decides whether the tool is allowed to run.
Supply a tool result with the original call ID and name for each call.
Use `ToolResultMessage::not_executed` for a call you declined. [Runnable tool loop](../examples/tool_loop.rs)

```rust
use opi_ai::message::ToolCall;
use opi_ai::schema::{CompiledSchema, ToolArgumentOutcome, validate_tool_call};
use serde_json::Value;

pub fn validated_arguments(
    call: &ToolCall,
    tools: &[(&str, &CompiledSchema)],
) -> Result<Value, Box<dyn std::error::Error>> {
    if call.arguments_error.is_some() {
        return Err("tool call has malformed final arguments".into());
    }
    let arguments = Value::Object(serde_json::from_str(&call.arguments)?);
    let ToolArgumentOutcome::Valid { normalized } =
        validate_tool_call(tools, &call.name, &arguments, None)??
    else {
        return Err("tool call arguments failed validation".into());
    };
    Ok(normalized)
}
```

This example uses `serde_json = "1"`. A parse marker, unknown tool, invalid
schema or mismatched arguments all stop execution. The validator can coerce
supported values and returns a new object while preserving the original
tool call for history.

For schema-constrained generation, set `ToolDef::constrained_sampling` to a
`ConstrainedSampling::JsonSchema` policy. `StrictPreference::Require` rejects
an unsupported route or schema. `Prefer` can fall back to ordinary tool
arguments. Validate the final call before execution in either case.

The strict projection requires a type, `anyOf`, or `enum` at each
Schema node. It makes optional properties nullable and adds all property
names to `required`. Gemini and Vertex select strict mode for Gemini 3
and later IDs by default. An explicit catalog `supportsStrictMode`
overrides the version check. Use `WireCompat::GoogleGenerativeAiConfigured`
or `WireCompat::GoogleVertexConfigured` when constructing the model in
Rust. On those Google wires, string and numeric
`const` constraints become single-value `enum` declarations. Anthropic
projects the supported object fields at the root and retains nested
Schema constraints and definitions. The registered argument validator
continues to use the original Schema.

For an integer field, tool argument normalization truncates a finite numeric
string toward zero before validation. For example, `"42.1"` becomes `42`.
For an array with one item schema for all positions, a single value can be
converted and wrapped. For example, `"7.5"` becomes `[7]` for an array of
integers. A tuple requires an array input. Failed validation reports the
ordered error paths and schema-derived reasons. Tool failures summarize
structured schema literals and omit argument values.
Agent registration and `compile_tool_schema` enable the standard formats.
A missing reference rejects an argument only if validation reaches it. Tool
declarations that use `$recursiveRef` must migrate to 2020-12 dynamic references
before registration or restoration from a saved declaration.

String `minLength` and `maxLength` count Unicode code points. With
`maxLength: 1`, precomposed `é` passes and `e` followed by U+0301 fails.
The same bounds apply to tool arguments before authorization.

## Validate JSON Schema directly

Use `opi_ai::schema::builders` to construct JSON Schema objects, including
closed or open objects, optional fields, tuples and recursive resources.
Pi's `oneOf` maps to `one_of`, and `Optional` maps to `Property::Optional`
or `opt`. `obj` preserves JSON property names such as `__proto__`. An object's
`properties` serialize in insertion order, while the generated `required`
list puts integer-index keys first in numeric order. A builder's `default`
is an annotation, so coercion leaves a missing field missing.

`schema::compile` accepts those objects and plain JSON schemas. It reports
missing references at compilation and treats `format` as an annotation.
`compile_with_formats(schema, true)` enables all 21 built-in format checks. Start
with `standard_formats()` to call a predicate directly or to extend or
override the table passed to `CompileOptions::formats`. A caller-supplied
table asserts only the registered names and only runs on strings. The `iri`
check substitutes an IPvFuture host only below 2,048 UTF-16 code units.
Use `compile_with_options` to register other schema documents by URI.

The default draft is 2020-12. Set `CompileOptions::draft` to `Draft::Draft7`
when `$ref` must ignore sibling keywords. This setting applies to the root
and all reference targets. `$schema` and `$vocabulary` are metadata for this
API. Registering a custom meta-schema by URI makes it available to `$ref`.
Format assertions still come from the caller's `formats` table. Draft 7
`contentEncoding` and `contentMediaType` are descriptive metadata, so an
encoded string is validated as a string and returned in its original form.

In 2020-12, `unevaluatedProperties` and `unevaluatedItems` use annotations
from successful applicators at the same instance location. Each subschema
containing either keyword checks its local scope before contributing
annotations to a parent applicator. Modern `dependentSchemas` contributes
these annotations. Legacy `dependencies` only asserts its requirements.
The public API exposes the effects through the verdict and ordered errors.

References resolve offline. Named resources and anchors are indexed
along schema keywords such as `$defs` and `properties`. An explicit JSON Pointer
can also select an object in annotation data. File drive URLs retain their
authority during lookup. Type arrays match any recognized member. Unknown names
and non-string members match no JSON value. Compilation reports
`SchemaError::InvalidSchema` with the pointer to an active `properties` entry
whose value is neither an object nor a boolean.

`CompiledSchema::check` validates the input as given. `errors` returns all
reported failures in order with a JSON Pointer, keyword, and reason.
Standalone reasons can quote declared `const` and `enum` literals.
`first_error` returns the first entry from that report. `coerce` returns a
converted copy for callers to validate. Coercion probes use the original
document's reference context. When Draft 7 ignores a `$ref` sibling during
validation, conversion can still use its `patternProperties` on object input.
An invalid matching pattern then returns `SchemaError::Regex` during
conversion. Array conversion can use `prefixItems` as a hint in either draft.
These methods preserve the input.

The Rust builders, validator and coercer use `serde_json::Value`. Pass the JSON
declaration directly when migrating a Pi `unsafe<T>(schema)` call. Pi returns
that declaration unchanged at runtime, and `T` controls TypeScript narrowing.
In Rust, call `coerce`, validate the converted value, and use
`serde_json::from_value::<T>` for the caller's type. Deserialization can still
fail. For example, `[256]` passes an array-of-integers schema but exceeds the
element range of `Vec<u8>`.

Pi's `bigint`, `bytes`, and `undefined` refer to JavaScript host values. A
declaration that accepts only one of these host types rejects JSON instances
in Rust. JSON alternatives in a mixed declaration remain eligible. If Pi can
coerce a string through a host branch first, the Rust call may instead select
a JSON branch. For example, `"3"` becomes `3n` in Pi and JSON `3` in Rust for
`anyOf: [{type: "bigint"}, {type: "integer"}]`.

For data shared over JSON, use `integer` for values in the native integer
range and decimal text for larger integers. Use an array of integers from
0 to 255 and deserialize it as `Vec<u8>` for byte arrays. JavaScript's
`JSON.stringify` writes a plain `Uint8Array` as an object with numeric keys and
throws for `bigint`. Use `Value::get` to distinguish an omitted object field
from an explicit JSON `null`. JavaScript object serialization omits properties
with `undefined` values, writes undefined array entries as `null`, and returns
no JSON string for a top-level `undefined`.

Numbers supplied as native `serde_json` integers retain their exact value in
validation, conversion and serialization. For example,
`18446744073709551600` stays that unsigned integer. A JavaScript consumer
reading the serialized JSON as a `Number` rounds it to binary64. For an
integer token outside the native `i64` and `u64` ranges, the ordinary Serde
JSON parser uses a finite binary64 value where representable.

## Save and replay a conversation

Build a `TranscriptContext` with `transcript::normalize_context`. Store
assistant turns and matching tool results in order before sending the next
request. Use `append_system_change` to record later instruction or tool
changes at the point where they happened. You can serialize the canonical
`TranscriptContext` with Serde and restore it into the next
`Request::context`.

To continue with another provider, select its `ChatModelRecord` and reuse the
saved transcript. Call and result IDs are mapped together for the target wire.
Replay keeps signed reasoning for the originating wire, provider, and model.
Foreign reasoning and its thought signatures are removed from the projected
history. The same rules can be inspected through `replay::project_replay`.
`replay::split_error_tool_result_images` prepares text and ordered attachments
for APIs that reject images inside error results.

Use `transcript::resolve_transcript_tool_placement` to inspect the top-level list
and the count of system messages it covers for a history. On addition-only
routes the request compiler ignores ineffective changes, folds the state
through the last effective withdrawal or repeat declaration, and keeps
subsequent additions in place. Responses routes with native `additional_tools`
place initial and replacement definitions inline. They send withdrawals as
instructions to the model.

Use `Request::projection.replay = ReplayProjection::Strict` to reject
lossy replay and `Request::projection.temporal = TranscriptProjection::Strict`
to require the original timing of system and tool changes. Temporal strict
rejects withdrawals that the route can express only as text. Rejections finish
before credential resolution, payload callbacks and transport use. Inspect the
returned message's `projection` for the applied transformations.

## Estimate a transcript's context usage

Call `context::estimate_context_tokens(None, transcript.messages(), &[])` on a
normalized transcript. `ContextUsageEstimate` gives the total, provider usage at
the anchor, estimated tail and the anchor's zero-based index. An absent anchor
means the entire transcript was estimated. Callers with separate instructions
and tool declarations can supply them through the first and third arguments.
Normalize those inputs first when you need to model their position in history.

`estimate_text_tokens` counts UTF-16 units at 3.5 per token.
`estimate_text_and_image_content_tokens` accepts `TextAndImageContent::Text`,
`Input` or `Output`. Each image adds 4,800 units. The sum for a user, assistant
or tool-result message rounds up once. `estimate_message_tokens` adds separate
rounded estimates for a system message's rendered text, added definitions and
removed references. It counts finalized tool arguments as compact JSON and
counts the redacted reasoning placeholder. The original arguments and encrypted
data remain available to replay.

`calculate_context_tokens` uses an independently reported positive total or
the sum of the four known parent buckets. Reasoning and one-hour cache writes
are subsets. A zero or unavailable total and incomplete parent buckets yield
zero. An assistant response can anchor the estimate when its usage is positive,
its timestamp is at least as recent as every earlier message, and its stop
reason is outside `Error` and `Aborted`. A newer summary inserted before a
retained reply can invalidate that reply's usage. The estimate then uses the
eligible earlier anchor or the remaining content.

## Choose request options

Set shared call inputs on `Request`. `Models::stream_simple` applies the
explicit fields from `SimpleOptions` over that request. Omitted scalar
overrides keep the request value. Registered native adapters also accept
typed protocol options through `NativeOptions`.

Use `request_options::clamp_max_tokens_to_context` to inspect the context
limit before dispatch. A registered chat model supplies a positive context
window. Simple calls fit their limit to the estimated transcript and safety
margin before the adapter applies its wire rules. For example, ordinary
Responses raises a positive limit below 16 to 16. Typed native callers can
choose the protocol limit explicitly. `request_options::resolve_sampling_params` selects the supported
reasoning level, then merges model defaults, level defaults and call values
in that order. OpenAI Chat and Responses use this resolution for their
payloads. An explicit empty map preserves the lower-priority values.

`request_options::thinking_budget_for_level` uses the high budget for `xhigh`
and `max`. Native OpenAI Chat accepts an explicit budget for either extended
level. For legacy numeric Anthropic thinking, the simple entry fits the
requested level's budget inside the final model and context ceilings. This
pipeline reserves up to 1,024 tokens for the answer during the calculation.
Enabled Anthropic thinking uses the provider's 1,024-token default when the
calculation yields zero. Only a string `Request::metadata["user_id"]` is
sent from the request's metadata on Anthropic Messages.

Use `CacheRetention::Disabled` to request cache opt-out, corresponding to
Pi's `cacheRetention: "none"` on Anthropic Messages. `CacheRetention::None`
keeps the adapter's defaults.

## Inspect requests and handle failures

Use `Request::callbacks` for the projected payload, response headers and
parsed raw events on supporting adapters. `with_on_payload` can observe or
replace the body. `with_on_response` exposes the HTTP status and headers.
`with_on_raw` sees parsed provider events before public event mapping.
HTTP observers expose separate header fields and decode HTTP byte-string
values as Latin-1. `headers_to_record` accepts a typed HTTP header map when
you want a Fetch-style view. It joins repeated ordinary fields and keeps
the last `set-cookie`. Use `merge_provider_header_sources` for nullable
configured or per-call options, then let the adapter validate wire admission.
For Anthropic Messages, OpenAI Chat, OpenAI Responses and Azure Responses,
the observer runs after bounded acquisition of a rejected body and before
the retry decision. On success, it runs before reading stream bytes. Bedrock
reports headers before reading the body on each attempt. Gemini and Vertex
report only failed statuses, with an empty header list.
Callback errors stop the call and prevent automatic retry. For request spans
and metrics, pass a host recorder through `Request::telemetry_context`.

For a failed chat call, check `CallFailure::cause()` and save `message()`
if you need the partial result. Use `message::is_context_overflow` to check
provider diagnostics and usage against an optional model window. It counts
input and cache reads. A normal stop requires usage strictly above the window.
A `Length` result requires zero output and at least 99% of the window.
`message::get_overflow_patterns()` exposes the ordered, read-only provider
patterns for testing diagnostics. The full predicate also applies rate-limit
exclusions and a Cerebras-specific check.

On a successful `Length` result, `message::is_recoverable_length` compares
reported output with the original positive output limit before context
clamping. Explicit zero can be recoverable. Unknown usage stays unknown.
The predicates let callers decide when to reduce context and retry.
For failed replies, use
`retry::classify_whole_call_retry` to distinguish transient failures from
abort, quota exhaustion and context overflow. Each whole-call retry starts
a new generation.
[Cancellation and cleanup](transport.md#finish-or-cancel-a-chat-call)

## Identify the calling application

Set chat defaults with `Models::set_chat_identity(Some(identity))`. For a
single call, pass `Request::with_client_identity(identity)`. The request
overlays the collection field by field. `Attribution::Disabled` clears
attribution inherited from the collection. `set_chat_identity(None)` clears
the collection's setting for future calls.

OpenAI Chat Completions, ordinary OpenAI Responses, Anthropic Messages and
Gemini GenerateContent use these defaults. Configured, model and call
headers take precedence. The adapters honor supported explicit removals
and protect provider-managed authentication and identity headers.

`identity::ClientIdentity` can generate a short or detailed Opi SDK
`User-Agent` or use your supplied value. `identity::SDK_VERSION` comes from
the crate manifest. Set `Attribution::App` to add your app's title,
referrer and categories at OpenRouter, invoke origin at NVIDIA, or client
name at OpenCode. OpenCode's chat session header comes from `Request::session_id`.
