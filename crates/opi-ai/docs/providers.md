# Choose an API or connect an endpoint

[简体中文](providers.zh.md) · [SDK quick start](../README.md#quick-start)

Use the selected model's wire API. A provider ID can serve several APIs.
For example, GitHub Copilot routes by model across Chat Completions, Responses
and Anthropic Messages. To inspect a chat model, read `ModelInfo::wire_api`,
`capabilities`, `base_url` and `compat`. Start with [provider setup](provider-auth.md).

## GitHub Copilot chat headers

Routes named `github-copilot` generate the three Copilot chat headers.
`X-Initiator` uses the final role after the route preserves or folds system
messages. Image content in any user or tool-result turn enables
`Copilot-Vision-Request`. Both decisions use the history before protocol
replay and payload callbacks. Vision-capable Copilot Responses requests
send image blocks in tool outputs and keep their call IDs.

The catalog supplies the client and editor identity. A custom record without
those fields uses the configured `ClientIdentity` or the SDK default
`User-Agent`. The SDK protects the catalog identity and dynamic headers
from call and callback overrides. Use model metadata for a custom client
identity and `Request::with_client_identity` for the fallback. Ordinary
application headers can still be set, removed or transformed.

`opi_ai::api::github_copilot_headers` exports `infer_copilot_initiator`,
`has_copilot_vision_input` and `build_copilot_dynamic_headers` without any
transport feature. These functions use the supplied message slice as-is.

## Connect a compatible endpoint

Reuse the Chat Completions adapter when your server accepts OpenAI-style
chat requests. For example, call `local_models("http://127.0.0.1:11434/v1", id, key)?`,
where `id` matches a model served by your endpoint. Copy the context and
output limits from your server configuration. Use the server's API key or an
application-chosen placeholder on a keyless local server. Then call the
[quick start's `ask`](../README.md#quick-start) with the returned collection,
provider `"local"` and that model ID.

```rust
use std::sync::Arc;

use opi_ai::http::HttpClient;
use opi_ai::providers::openai::OpenAiChatProvider;
use opi_ai::{
    AuthProvenanceSource, AuthScheme, ModelCapabilities, ModelInfo, Models,
    RegistrationError, StaticAuthResolver, WireApi,
};

pub fn local_models(
    api_base: &str,
    model_id: &str,
    api_key: String,
) -> Result<Models, RegistrationError> {
    let model = ModelInfo::new(
        model_id,
        model_id,
        WireApi::OpenAiCompletions,
        ModelCapabilities::new(32_768, 4_096).with_streaming(true),
    )
    .with_base_url(api_base);
    let provider = OpenAiChatProvider::for_route(
        Some(api_base.into()),
        "local".into(),
        Default::default(),
        vec![model],
        Arc::new(HttpClient::new()),
    );
    let resolver = StaticAuthResolver::new(AuthScheme::Bearer, api_key.into());

    let mut models = Models::new();
    models.register_route(
        Box::new(provider),
        Arc::new(resolver),
        AuthProvenanceSource::Static,
        Default::default(),
    )?;
    Ok(models)
}
```

An explicit model API base ending in `/v1` gets the `/chat/completions`
suffix. If your server uses a different path or field name, set the record's
`WireCompat::OpenAiCompletions` through `ModelInfo::with_compat`. Inspect
`chat_completions_path`, `max_tokens_field`, `usage_in_stream` and
`supports_finish_reason` for common compatibility issues. Use
`Request::extra_headers` for app headers and configure authentication
through the resolver.

## Use reasoning and native options

Set `Request::thinking` with `enabled: true` and the desired `ThinkingLevel`.
Use the model's `thinking_level_map` to present supported levels. The simple
entry uses the model's level mapping and can select an adjacent supported
level. For example, a Gemini or Vertex model that requires thinking uses its
lowest supported discrete level when thinking is disabled.

Simple calls resolve an omitted `Request::max_tokens` from the model and
reduce the ceiling to fit the estimated context remaining. Pi Messages
routes such as Radius keep their own limits, as do native and direct calls. For Chat Completions and Responses
adapters that support `Request::sampling_params`, per-key overrides apply
in order from model defaults to effective thinking level to request
parameters. An empty map keeps inherited keys.

To request prompt caching, set `Request::cache_retention` to `Short` or
`Long` on models that support the desired retention. Use `Disabled` to
suppress cache and session-affinity hints, or `None` to keep provider defaults.
For routes that use session affinity, reuse the same `Request::session_id`
across calls in the session. [Usage and cache pricing](cost-pricing.md)

The built-in Mistral catalog selects `WireApi::MistralConversations`.
It sends `POST /v1/chat/completions` with a Bearer credential. The typed
`api::mistral::MistralOptions` controls tool choice, reasoning effort and
prompt mode. On simple calls the model's level map selects
`reasoning_effort`, or a reasoning model without a map uses `prompt_mode`.
The `providers::mistral::mistral_provider` factory provides the separate
OpenAI-compatible Chat route.

On the native wire, `supportsStrictMode: true` lets a tool request strict JSON
Schema sampling. By default, a preferred strict tool uses its original schema,
and a required strict tool fails before the payload callback and HTTP request.
`supportsMidConvoSystemMessages: true` keeps later system instructions in
place. Declare either flag in catalog `compat` or use
`WireCompat::MistralConversationsConfigured` on a Rust model record.

With caching enabled, a nonempty session ID supplies `prompt_cache_key` and a
default `x-affinity`. Model headers and nullable call headers can override or
remove affinity. The client identity supplies the User-Agent. While the call
is active, a successful response with a body emits `Start` after the response
callback and before any SSE content event. The stream retains partial content
and observed usage on cancellation. Wait for cleanup with `result_after_cleanup()`.

Pi Messages, including Radius, sends `POST <base>/messages` with a Bearer
credential and the ordered Pi transcript. Later system updates use
`toolsRemoved: [{"name":"tool"}]`. Historical assistant usage includes token
buckets, the total and cost. Use `api::pi_messages::PiMessagesOptions` for
native tool choice and `?debug=1`. The calling app can set the client identity
and override or delete ordinary headers with `RequestCallbacks::with_chat_headers`.
Use the auth API to supply the Bearer credential.

The SDK publishes `Start` on a gateway `start` frame. The first structured
`done` or `error` ends the stream. Start frames can reuse an existing
content index or append the next block. A tool end frame updates its started
tool block with the gateway's final arguments. Terminal responses retain the
gateway's usage, cost, physical model, response ID and rewrite metadata when
reported. On failure or cancellation, `CallFailure` carries any observed
partial reply. Call `result_after_cleanup()` to join cleanup.

For Responses function calls, indexed argument-completion frames supply the
complete argument text. They may append a suffix or replace the text already
received. The item end finalizes the call under its established identity
when its type matches the open slot.
Frames without an output index cannot change a function call. The terminal
output array can close a matching open slot when it carries the complete
arguments and the item is completed or uses the legacy status-less shape.
A length terminal preserves both known IDs for replay and leaves open
arguments as partial output. Anthropic, Bedrock, and Pi Messages report an
error when a tool-use terminal leaves a tool block open.

Ordinary OpenAI Responses routes, including custom routes, derive
`prompt_cache_key` from the first 64 Unicode code points of a supplied session
ID. An empty ID produces an empty key. Model `promptCacheKeyMode` can be `auto`
(the default), `enabled`, or `disabled`. Model `disabled` omits the generated
key. `CacheRetention::Disabled` omits both the generated key and affinity
headers. With a nonempty ID, the `openai` format sends `session-id` and
`x-client-request-id`, `openai-nosession` sends only `x-client-request-id`,
and `openrouter` sends only `x-session-id`. The headers use the full ID.
Mapped routes still honor an explicit legacy `sendSessionIdHeader: false` in
an opi model catalog snapshot by omitting generated session affinity.

Configure explicit route values with `ProviderHeaders::try_for_openai_responses`
and pass the result to `OpenAiResponsesProvider::for_route`. Both
`Models::stream_simple`, resolver-backed `Models::stream`, and `Models::prepare_call`
merge route, resolver, model and call options in that order, ignoring case and keeping the winning
spelling. `Models::stream_direct` uses the adapter's model defaults, then
automatic affinity, then route and call options. Use the documented lowercase
names for overrides. As in Pi's OpenAI SDK, different spellings can coexist
during assembly and are resolved in insertion order
when HTTP names are normalized.

Implement `AuthResolver::resolve_scoped_chat` to supply header options for the
selected model and call environment. Return
`opi_ai::auth::ResolvedChatAuth::new(auth, headers)`.
The default delegates to `resolve_for_endpoint` and supplies no additional
headers. Models resolves once for each logical call, including a prepared
call whose attempts reuse the same resolution. The adapter rejects protected
resolver headers before any transform or payload callback. Keep credentials
in `ResolvedAuth`. Editable metadata follows the ordinary redirect policy
and may reach another origin after a redirect.

For per-call removals, use `RequestCallbacks::with_openai_responses_headers`.
Its entries follow `Request::extra_headers`. `None` clears the field and
`Some(String::new())` sends an empty value. These options affect HTTP headers.
The JSON cache key follows the session and cache policy.

`RequestCallbacks::with_openai_responses_header_transform` receives the merged
options, including removals, after the Models resolver. The adapter awaits
it before applying the returned options to the model and affinity defaults
and calling the payload hook. Omitting an option can expose its default,
while returning `None` suppresses the field. The hook runs once per logical
call. Auth and provider-managed transport headers are protected. The
assembled-header hook still operates on the resulting header list.
`CacheRetention::Disabled` permits explicitly supplied affinity headers.

Resolver-backed Responses calls to OpenCode Zen, OpenCode Go, or the exact
`opencode.ai` host add `x-opencode-session` from a nonempty session ID below
route, resolver, model, and call headers. This routing header also applies when caching
is disabled. Models uses the registered ID for routes with a provider alias.
When the options transform omits the field on a built-in
OpenCode route, the adapter restores it from the session ID. Return `None`
using any casing to remove it, or return an empty string to send an empty
field. Custom routes merge the returned options with their model defaults. The
assembled-header hook runs after this step and can still remove the field.

Responses header values encode Latin-1 characters as single bytes and trim
surrounding HTTP whitespace. The JSON cache key preserves the original Unicode
code points. Values outside Fetch's ByteString range yield a redacted request
error after the payload callback and before any HTTP send. To keep a
Unicode cache key with automatic affinity enabled, supply valid replacements
using the exact generated header names for the selected format.

### Chat header options and OpenCode routing

Use `RequestCallbacks::with_chat_headers` for Anthropic Messages, OpenAI Chat
Completions, ordinary OpenAI Responses, and Gemini. Call options overlay
`Request::extra_headers`. Use `None` to remove a field and
`Some(String::new())` to send an empty one. The Responses-specific builders
take precedence for the corresponding Responses options or transform.

`RequestCallbacks::with_chat_header_transform` awaits an edit of the merged
options after Models resolves auth and before the payload hook. Prepared
attempts reuse its result. Direct adapters with injected auth apply explicit
options and skip this transform. The assembled-header transform can still
edit the final `x-opencode-session` field.

On resolver-backed calls, OpenCode Zen, OpenCode Go, and the exact
`opencode.ai` host derive `x-opencode-session` from the nonempty session ID.
Route, model and call entries override it in that order. The built-in
factories also fill the session header when none of the returned options names
it, including when called directly with auth. Any case spelling with `None`
suppresses this fallback. The header routes the conversation even with
`CacheRetention::Disabled`.

OpenAI Chat Completions and Anthropic Messages overlay exact spellings
before encoding. A different spelling can leave an earlier invalid value in
the input to HTTP validation. Gemini resolves case and removals first. On
these options paths, Latin-1 values use single HTTP octets. An invalid value
produces a redacted request error after the payload hook and before a
generation request. The built-in OpenCode Messages route sends `beta=true`.

Anthropic Messages accepts `anthropic-beta` from `AuthResolver::resolve_scoped_chat`,
`ProviderHeaders::try_for_anthropic_messages`, `ModelInfo::headers`, and
`RequestCallbacks::with_chat_headers`. Models resolves auth and its editable
headers once per logical call. Provider configuration overlays the resolver's
options by exact spelling, preserving their positions. Models then merges
model and call options case-insensitively, with later entries taking
precedence.

The Models options transform receives the merged options before the payload
hook. Omitting beta in the transform restores the model's beta or the
adapter's feature defaults. A direct call with injected auth applies model
and call options. When the payload leaves no list, the adapter overlays the
options on model defaults by exact spelling before folding case.

The payload hook sees the selected comma-separated features trimmed and
deduplicated in order. `None` suppresses the computed list and removes the
matching default header. An explicit empty string sends an empty field. The
adapter removes `betas` from the body and projects the final list into one
`anthropic-beta` field. If the hook removes the list or returns `null`, the
configured header can still supply its original value. An empty list
overrides that value with an empty field. Federation appends the required
OAuth beta when absent. An invalid payload beta fails before any network
request. An invalid configured field that survives header merging can fail
during generation setup after a federation exchange. Header errors redact
the value. Managed authentication, version, and transport fields follow
their existing admission rules.

An Anthropic Messages payload callback can set `user_profile_id` and
`workspace_id` as strings. The adapter removes both keys from the JSON and
sends their values as `anthropic-user-profile-id` and `anthropic-workspace-id`.
A payload value replaces the matching default header. An absent or null
value leaves that header in place. An empty string sends an empty field.
Values use the Fetch header encoding, including Latin-1. A payload value that
cannot become a header ends the call before any network request and is
redacted from the error. These fields apply to Messages. The federation
grant gets its workspace from `ANTHROPIC_WORKSPACE_ID`.

Use `output_config.format` to set structured output in a Messages payload
callback. The adapter also accepts the deprecated `output_format` and moves it
into `output_config.format` on the wire, preserving settings such as `effort`
and `task_budget`. A missing or null `output_format` leaves the body as provided.
Two non-null format objects produce a redacted request error before any
credential exchange or generation. Thread selection uses the callback's
original `output_config`. A matching thread reply can be claimed before a
format conflict ends the call.

`CacheRetention::Disabled` omits generated Anthropic cache markers, session
affinity and message threads. A conversation cache marker goes on the
eligible final block of a trailing user or system message. Tool results
carry their explicit success or failure flag. With managed effort, the
top-level effort stays low and the per-turn markers carry the actual level.

### Anthropic workload federation transport

The federation token endpoint accepts HTTPS and loopback HTTP. The grant
follows same-origin 301, 302, 303, 307 and 308 redirects under the
`HttpClient` redirect limit, which defaults to 20 hops. Statuses 301, 302
and 303 change the POST into a GET with an empty body. Statuses 307 and 308
keep the method and body. Redirects that change the scheme, hostname or
effective port fail with a redacted auth error before the next send.
Endpoint URLs and redirect targets with embedded user information are rejected.

Federation grants carry the SDK's beta and User-Agent headers. The managed
bearer token and model and call headers go to Messages after a successful
exchange. HTTP/1.1 applies to both requests on this route, using the
configured proxy and the client's frozen TLS trust. A failed grant ends
before Messages is sent, and Messages uses the existing call retry budget.

### Anthropic message threads

Send a nonempty `Request::session_id` and the full local transcript on each
turn. Anthropic Messages uses server-side threads by default on
`api.anthropic.com`. Set `AnthropicMessagesCompat::supports_message_threads`
to `Some(true)` for a gateway that forwards the thread field or
`Some(false)` to opt out.

The payload callback sees the complete request. When its settings and
history still match the previous reply, the adapter sends only the suffix.
It retries a rejected thread once as a new thread or a full request without
threading. The diagnostic keeps the reason and redacts the server's text.
Transport retries share the existing attempt budget across the resend.

Set `request.projection.disable_continuation = true` for cache warming.
It sends full history and retains the conversation's existing thread.
Call `Models::cleanup_session_resources(Some(session_id))` after the session
ends to forget the remembered reply and endpoint rejection. This clears
local session state. Server-side expiration is managed by the endpoint.

### Native operation options

For API-specific options, register a `ChatApi` with `Models::register_chat_api`.
Keep the complete `ChatModelRecord` for that route and create options with the
returned handle's `options(value)`. Pass them to `Models::stream` or
`Models::complete`. The adapter and options type must match the handle. If the
record carries an exact API ID, it must also match the handle and the adapter's
wire.

For an existing Pi `compat` caller, `stream_simple` and `complete_simple`
accept neutral options. Use `stream` or `complete` for provider-specific
options and `stream_direct` or `complete_direct` when you already hold
resolved credentials. Each Rust call names its complete record and uses the
adapter registered on that `Models` instance. Bedrock native calls use the
selected Claude record's output limit when `Request::max_tokens` is absent.

Set `BedrockOptions::request_metadata` with string pairs, or use
`BedrockOptions::with_request_metadata` to send an explicit empty object.
Entries reach Bedrock without local size or prefix checks. A payload callback
can add `guardrailConfig` with `guardrailIdentifier`, `guardrailVersion`,
`trace`, and `streamProcessingMode`. The wire adapter omits null and unknown
guardrail fields. Raw stream callbacks receive the guardrail trace. A
`guardrail_intervened` or `content_filtered` stop produces a stream error
with the raw stop reason and the usage processed before the stream ends.

Use `Models::register_route` with a provider and a resolver when you want that
provider's models to appear in catalog lookup. Use
`Models::register_chat_api_route` to publish a typed `ChatApi`'s complete model
for consumers that select by `provider:model`, such as `opi-agent`. One
provider can publish models for several typed chat APIs on the same wire.
The published models carry their exact `ApiId`, and the adapter supplies
its simple options. A caller-built record can select an adapter using
`info.with_api_id(ApiId::new(id))` before constructing its `ChatModelRecord`.
An explicit ID without a matching active adapter and wire fails before auth.
Records without an ID use the provider's wire routing.

API registrations at a provider share its most recently installed resolver.
An upsert replaces that API's published records and keeps sibling models.
Within the active typed catalog, the latest publication for a model ID owns
that name. An already-started SDK call retains its adapter and resolver.
An adapter can report its exact response identity with `ApiKind::Custom(ApiId)`.
Applications can also register image, classifier and deferred adapters.

Enable `builtins` for the bundled collection, or select a `provider-*` feature
when wiring a single adapter yourself. [Cargo feature declarations](../Cargo.toml)

Registration binds the compiled adapter. `Models::stream_simple` schedules
request setup and generation even when the caller has yet to poll the stream.
The request span records the requested reasoning level at construction.
The adapter applies its reasoning mapping during setup after the initial
cancellation and option checks.

Use `Models::prepare_simple_call_with_policy` when the caller schedules
individual attempts and needs the neutral option handling of
`stream_simple`. It applies the same option overrides and model defaults,
resolves credentials, and freezes the call before any attempt can start.
`PreparedProviderCall::start_attempt_with_telemetry` retains the requested
provider, model, and API identity when it must synthesize a failure. This
also applies when the consumer starts the stream and aborts it before the
adapter supplies an assistant message. After cancelling the request token,
consumers can query `StartedChatStream::can_drain_cancellation` to identify
an installed cooperative source and consume its cancellation tail.

## Select the operation

| Task | Entry point and input |
| --- | --- |
| Chat with an image | Select a chat model with `capabilities.supports_images` and add `InputContent::Image` to the user message. Bedrock Converse needs bytes or base64 input. |
| Generate an image | Select with `Models::image_model` and call `generate_images`. Built-in image generation uses OpenRouter. Read image bytes from the base64 data in `ImagesOutput::Image`. |
| Classify data | Select with `Models::classifier_model` and call `classify` with state and typed questions. Read each `ClassifierAnswer` from `ClassifierResult::answers` by question ID. |
| Retrieve a deferred response | Keep the handle supplied by a registered deferred backend. [Fetch and cancel deferred responses](transport.md#deferred-transport-semantics) |

Check the `error` field of both `ImagesResult` and `ClassifierResult`.
Chat, image generation and classification each have a distinct model
catalog. Examples are in the [SDK README](../README.md#images-and-classification).

Check an image record's `input` and `input_limits` before assembling reference
images. The OpenRouter adapter forwards image inputs in caller order. The
provider determines whether a request is supported. The adapter requests
image output and adds text to the requested modalities for models that declare it.

For classification with images, start by checking the record's declared
input capabilities and limits. Add image data to `ClassifierContext::images`.
TypeSafe System One accepts PNG or JPEG images. Cloudflare Workers AI Clef
accepts up to four PNG, JPEG or WebP images. OpenRouter System One uses the
selected model's modalities. OpenAI Decisions accepts at most 128 images and
requires an API key.

System One sends score labels in the question's `criteria` field. Its
results preserve the response ID and reported cache usage even when an
answer fails validation. OpenRouter System One also preserves a valid billed
total from the provider.

Classifier response observers receive each attempt's status and headers before
body acquisition. For llama.cpp, observation covers the completion requests.
The llama.cpp adapter reuses successful label IDs for the same server root,
model, and resolved credential. Changing the bearer or the resolved account ID
starts a fresh lookup. Concurrent calls can share a lookup and each keeps its
own cancellation token. A failed, cancelled, or split label is eligible for
another lookup. When a server changes a vocabulary in place, register a new
`LlamaCppClassifyApi` to read fresh IDs for that server and model.

OpenRouter image observers see rejected HTTP responses before retry. On a
successful HTTP status, the observer runs after reading the body and parsing
any JSON, including a status with an empty body. Invalid JSON syntax fails
during acquisition. Response shape errors retain the parsed output prefix, ID
and known accounting. An observer failure also retains the facts already read.
