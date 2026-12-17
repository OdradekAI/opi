## Unreleased

## 0.9.0 - 2026-12-16

### Breaking Changes

- `ToolCallArgumentMapper::with_string_field_transform` callbacks now take
  `(key, text, unchanged_bytes)`. Use `_` for the third argument to keep
  inspecting the whole decoded field.

- JSON and RPC stream redacted tool argument previews by default. Remove
  `--event-version` and Rust `with_event_version` calls. JSON announces schema 3.
  RPC announces event version 3 separately from its command schema. Place `--`
  before prompts that start with `-`.
- `CodingHarness::subscribe` returns an `AgentSubscription` that callers can
  unsubscribe when they finish reading events.
- Implement `AgentHooks::finish_turn` to return `TurnDecision::Stop` before
  `TurnEnd`. Observe `TurnEnd` through an event subscription.
  Use `SessionHeader::new` with the runtime-input binding and
  `Diagnostic::redacted_payload(mode).details` for public diagnostic details.
- Custom OpenAI Responses and Anthropic auth resolvers now use
  `AuthResolver::resolve_scoped_chat` and `ResolvedChatAuth`. Session-scoped
  requests and explicit lookups receive their model and per-call auth options.
- Use `Models::fetch_deferred` for the first terminal outcome and
  `schema::ValidationError` for tool argument failures. Catalog readers accept
  opi bundles with schema 2 and data schema 1. Identify the catalog by its
  verified content revision.

- Native Mistral requires a model opt-in for strict tool schemas. Set
  `supportsStrictMode: true` in the model catalog or use
  `WireCompat::MistralConversationsConfigured` with the flag enabled.
- Pi Messages gateways receive tool removals as `{"name":"tool"}` references
  in `toolsRemoved`. Stream content indices must address an existing block
  or the next consecutive block for a start event.
- Exhaustive `OpenAiCompletionsCompat` literals now include
  `requires_tools_with_tool_history`. Use `None` or `..Default::default()`
  for the default wire policy.

- Add `namespace: None` to existing `opi_ai::message::ToolCall` struct
  literals. Saved calls without a namespace still deserialize.
- `AssistantStreamEvent::ToolCallDelta::partial` is a `ToolCallDeltaPartial`.
  Read the message with `partial.as_ref()`, take it with `into_message()`,
  or use `partial: message.into()` when building an event. Serialized
  events and finalized tool arguments keep their existing formats.
- `AgentEvent::AgentEnd` now includes `new_messages` in delivery order.
  Add `..` to matches that only read the existing history snapshot.
- `Agent::new` seeds the history with the initial prompt and tool declarations
  when supplied. Keep the leading system message across complete state
  replacements when the original prompt should carry forward.
- `ApiKind` is now cloneable and non-exhaustive. Borrow or clone it where
  callers previously copied it and allow for custom API IDs in matches. Saved
  messages with the four existing API families keep their JSON encoding.
- Include `response_id: None` in custom `ClassifierResult` literals.
  The existing result constructors initialize the field.
- Ordinary `Models` chat calls deliver the terminal event and `result()`
  before source cleanup can finish. Use `result_after_cleanup()` when the
  caller needs to join cleanup and request telemetry.
- Deferred fetches deliver their terminal, result and public EOF before
  background cleanup can finish. `Models::stream_deferred` returns a
  scheduled `ChatCall`. Migrate callers that join cleanup to
  `stream_deferred(...).result_after_cleanup()`. Before dropping the call,
  use `abort()` to stop and join it, or retain its token for local cancellation.
- Standalone Schema compilation treats `format` as an annotation and fails
  on missing `$ref` targets. Use `compile_with_formats(schema, true)` to assert
  the standard formats or `compile_tool_schema` for tool registration.
- Schema compilation indexes named resources and anchors along schema
  keywords. For a schema stored in annotation data, use an explicit JSON
  Pointer. Tool declarations using `$recursiveRef` must migrate to 2020-12
  dynamic references before registration or session restore. Add `draft` to
  exhaustive `CompileOptions` literals or use `..CompileOptions::default()`.
- Migrate `AWS_METADATA_SERVICE_ENDPOINT` to the standard
  `AWS_EC2_METADATA_SERVICE_ENDPOINT` for Bedrock metadata credentials.
- For short model IDs, the SDK built-in Vertex route treats a custom base as
  a publisher models collection base for both Express and ADC. Gateways that
  require an ADC project and location should include
  `/v1/projects/{project}/locations/{location}` in `BuiltinOverrides::vertex_auth.base_url`.
- Azure Responses appends `/responses` to custom API bases. Remove the
  operation suffix from a custom base if the gateway expects a single
  `/responses` segment. Add `prompt_cache_key_mode` to exhaustive
  `OpenAiResponsesSourceCompat` literals or use `..Default::default()`.
- Ordinary OpenAI Responses uses `session-id` for the OpenAI affinity format.
  Update gateways that read `session_id`. Custom routes generate session
  affinity by default. Set `send_session_id_header = false` on a custom
  model to opt out of its generated cache key and headers.
- Add `disable_continuation: false` to exhaustive `ProjectionOptions`
  literals and `supports_message_threads: None` to exhaustive
  `AnthropicMessagesCompat` literals, or use `..Default::default()`.
- Add `model_headers: Default::default()` to exhaustive `CustomProviderConfig`
  literals. Use `$$` to keep a literal `$` prefix in editable custom provider
  headers that previously used it verbatim.
- Use `..OpiConfig::default()` for exhaustive configuration literals or
  initialize the `pi_radius`, `pi_copilot`, and `startup_model_explicit` fields.
- Standalone Radius OAuth resolves its paths from the gateway origin. Serve
  discovery, device authorization, and token exchange under `/v1/oauth` at
  the origin root.
- Codex payload hooks that edit the initial system prompt now target its
  instruction message in `input`. On routes with native tool changes, the
  initial `additional_tools` item precedes that message. Single user text
  uses an `input_text` block.
- The bundled catalog follows Pi 1.6.1 model IDs. Saved selections that
  reference retired built-in IDs need an ID from the current catalog.
- Add `requires_non_null_assistant_content: false` to exhaustive
  `OpenAiCompletionsCompat` literals or use `..Default::default()`.
- System One payload hooks and compatible endpoints now read score labels
  from the wire question's `criteria` field.
- Add `available_classifier_model_ids: None` to existing
  `OAuthCredential` and `Credential::OAuthToken` literals without Copilot
  classifier metadata. Older keychain entries can still be read.

### Added

- Agent listeners that only need tool lifecycle events can register with
  `subscribe_without_tool_deltas`.
- `ToolCallArgumentMapper::with_string_field_transform` transforms decoded
  Responses grammar input before delivering a tool argument preview.
- Added `InMemoryModelsStore` for sharing acknowledged model catalogs across
  SDK collections in one process.
- Added `opi_ai::test_support::faux` for offline tests with scripted replies,
  response factories, paced streaming, per-session usage and deferred handles.
- Added the public `api::github_copilot_headers` functions for deriving the
  chat initiator and vision fields from a message history.
- Added `message::get_overflow_patterns` for SDK callers testing provider
  diagnostics.
- Added public helpers for estimating text and image blocks and calculating
  context occupancy from provider usage.
- Added `streaming_json::StreamingJsonParser` for incremental display updates
  addressed by JSON member keys and array indices.
- Added request option helpers for context limits, thinking budgets and
  sampling at a requested reasoning level. `headers_to_record` projects
  an HTTP header map with Fetch duplicate-field rules.
- Added a public transcript tool-placement query and error-result image
  splitter for SDK callers that inspect provider replay.
- Added configurable SDK chat identity for OpenAI Chat, ordinary Responses,
  Anthropic Messages and Gemini GenerateContent. Hosts can set collection and
  request defaults for User-Agent and provider attribution.
- Added an in-memory `Agent::for_model` constructor, idle tool registration
  with host authorization, and packaged streaming and tool examples.
- Added context-only continuation, ordered asynchronous run subscriptions,
  and a `finish_turn` hook that can request one more context-only model call.
- Added `Agent::set_request_options` for SDK replay, sampling, headers,
  timeouts, caching, transport, retry hints, and request callbacks.
- Added `Agent::prompt_messages` for submitting a batch with pending system
  instructions. Agent records registered tool changes in system messages
  before dispatch, so subscribers and replay see the same declarations.
- Added `Models::register_chat_api_route` to expose a typed chat adapter to
  named-route consumers. Pi model-stream proxies preserve custom API strings
  in requests, assistant replies, public events and replay.
- Added `ModelInfo::with_api_id` and `api_id` for exact typed chat selection
  on caller-owned and published records.
- Added JSON Schema builders, structural equality, offline document
  registration, custom format checks and ordered validation diagnostics. Set
  `CompileOptions::draft` to `Draft::Draft7` for Draft 7 `$ref` behavior.
- Added the Pi 1.6.1 HTTP model-stream proxy route and a packaged Agent example.
- Added Pi Decision classification and Radius gateway classifier discovery.
  An invalid answer preserves the response ID and reported usage.
- Added `Models::import_radius_catalog` for migrating an embedded chat
  catalog from a legacy Pi Radius OAuth entry into a missing same-origin cache.
- The coding agent adopts the canonical Pi Radius gateway, default model,
  saved catalog, and account on first use. It stores account credentials in
  the OS keychain, scoped to the gateway origin. SDK hosts can register Radius
  alone and import its entry from Pi's `models-store.json`.
- The coding agent brings saved Pi GitHub Copilot OAuth accounts into the OS
  keychain on first startup or model listing. It carries forward chat and
  classifier lists and keeps explicit logout across restarts.
- The coding agent imports saved Pi OpenAI Codex OAuth accounts and their
  selected model. Codex can use the existing Pi `httpProxy` setting for model
  and token requests. Explicit logout prevents reimport.
- The coding agent supports `/login openrouter` and imports saved Pi OpenRouter
  OAuth keys and literal API keys into the OS keychain. Online terminal and RPC
  sessions refresh the account catalog in the background. Offline sessions use
  the bundled catalog or a snapshot for the selected key and endpoint.
- The coding agent uses `COPILOT_GITHUB_TOKEN` for Copilot when saved OAuth is
  absent. Environment-only users can start a session and list the full local
  Copilot chat catalog. An existing OAuth account keeps priority for requests
  and discovery.
- Added cross-process memory telemetry carriers, span links, settled trace and
  metric queries, and text rendering to `opi-telemetry`.
- Added `opi_telemetry::telemetry_now()` for memory recorders and custom
  adapters to share a wall-clock anchor with monotonic elapsed time.
- Added `opi_telemetry::testing::adapter_conformance` for custom adapter tests.
  Detailed recorder snapshots include parent and link carriers and explicit
  histogram contexts, including exemplars from another recorder.
- AWS and Vertex ADC credential transports accept explicit extra CA roots
  and an optional credential proxy. Each transport verifies TLS separately
  from the model client.
- Ordinary Responses accepts per-call header removals and an async Models
  header-options transform before the adapter applies its defaults.
- `AuthResolver::resolve_chat` supplies editable headers with authentication
  for ordinary Responses and Anthropic Messages. Model and call options can
  override or remove them.
- `RequestCallbacks` accepts nullable chat header options and an async Models
  transform for Anthropic Messages, OpenAI Chat Completions, Responses, and Gemini.
- Anthropic Messages can continue a session with only new messages, resend a
  rejected thread, and forget thread state during session cleanup.
- Custom mapped routes expand environment values in provider and model header
  templates per call. `Models::get_chat_auth` exposes the resolved chat
  credential and header options with a scoped environment and cancellation.
- `Models::get_chat_auth_with_options` accepts a candidate key for a
  supporting built-in method and a minimum lifetime for store-owned OAuth.
  A fresh token can be queried without entering the mutation queue.
- `Request::with_auth_api_key` supplies a candidate key for one Models chat
  call. Mapped custom routes use explicit keys before reading the credential
  store, both for auth queries and when sending requests.
- Built-in Bedrock and Vertex accept a candidate key and scoped environment
  in chat auth lookups and Models calls. A candidate bypasses store reads
  and is interpreted by the selected AWS or Vertex credential method.
- Added the Qwen Token Plan Individual CN catalog and both published GitHub
  Copilot classifier routes to the built-in SDK collection.
- Added `ModelInfo::supported_thinking_levels()` for rendering a model's
  effective reasoning levels while retaining the declared mapping metadata.
- Added the standalone `opi-ai` OAuth CLI with `help`, `list`, and `login`.
  It uses the SDK's OAuth flows and writes Pi-style credentials to the
  current directory after a successful login.
- `opi-ai login` accepts `--browser` for system browser handoff and
  `--no-browser` for headless sign-in. Its OAuth HTTP client can add roots from
  a PEM bundle named by `NODE_EXTRA_CA_CERTS`.
- Added `opi --refresh-models` for the public Anthropic, OpenAI, Copilot,
  and Codex model catalogs. Add `--force` to revalidate within four hours.
  Model listing and new sessions use the cached chat metadata offline.
- `opi --refresh-models` also checks OpenRouter account models, limits, and
  prices. Offline model listing and new sessions restore the snapshot for
  the configured key and endpoint.
- Terminal and RPC sessions refresh configured public catalogs in the
  background and expose published chat models during the session.
  `--offline` or `PI_OFFLINE` skips automatic catalog network checks.
- `CodingHarness` lists classifiers visible to the current GitHub Copilot
  account and runs known models through Decisions and System One. The calls
  share product credentials and report response heads, usage, and cancellation.
- `CodingHarness` also exposes the built-in TypeSafe, OpenRouter, OpenCode Zen,
  Vercel AI Gateway, OpenAI Decisions, and Cloudflare Workers AI classifiers.
  Configured Radius gateways expose classifiers from their restored catalog.
- `CodingHarness` discovers OpenRouter image models and generates images with
  the current product credentials. Image results include ordered content,
  response IDs, and known costs. Cached image catalogs follow the selected key
  and endpoint.

### Changed

- Use `opi-align` to review or align Opi by Pi version, crate or behavior.
  The streaming argument and tool schema replays accept `--list-cases` to
  show SDK and Agent entry points without a build. The independent `opi-eval`
  operator keeps each benchmark run separate. Use `compare` offline with
  an earlier Opi or Pi snapshot and `export --id` to write bilingual
  summaries to `docs/eval/`.
- Retired the `opi-implement` Phase workflow. Current work uses task-scoped
  context, requested Wayfinder decision mapping, and ADRs for accepted
  architectural choices. Workspace smoke verification remains under repository
  `scripts/`.
- `opi-agent`: parallel tool batches now deliver completed futures directly
  from the owner loop while retaining progress acknowledgements, reducing
  cancellation scheduling overhead without changing event or result ordering.
- Agent preview-only subscribers now consume a borrowed active-tool view, while mixed subscribers retain the complete public event path. Growing redaction resumes after a verified prefix.
- Session persistence batches prepared messages and the new leaf into one write and one sync. CLI JSON uses the native stdout path only for safe synchronous handles and keeps the acknowledged writer for overlapped Windows pipes.
- Closed modern tool schemas use the conservative FastSchema path. References, compositions, formats, patterns, unknown keywords and older drafts keep the existing evaluator.
- CLI JSON and RPC consume the active redacted tool preview. SDK consumers
  can select `Agent::subscribe_tool_previews` for the same view. Text runs
  release their listener after each prompt. Session turns synchronize the
  prepared entries and leaf together before publishing their new tip.

- Reuse streamed argument prefix buffers and the CLI JSON writer's flush
  confirmation channel during long tool parameter streams.
- Reduced the cost of rebuilding streamed tool argument previews containing
  non-ASCII text. CLI JSON and RPC keep the same redacted, ordered updates.
- Agent reuses released tool argument buffers between streaming updates.
  Subscribers can retain individual redacted events as immutable snapshots.
- Reduced local Faux and SDK chat overhead by polling the installed attempt
  directly and keeping progress in the execution task. Interrupted tasks
  publish their last snapshot before the caller receives the failure.
  Faux streams chunks from the original scripted response and moves route
  identity into successful replies. Clones of custom API IDs share their
  immutable string storage.
- Reduced cumulative allocation for streamed tool arguments by sharing
  immutable argument prefixes and expanding them when callers read a preview.
  Responses shares the prefixes of all interleaved function calls in each
  tool delta.
- Schema `minLength` and `maxLength` count Unicode code points in both
  direct validation and tool arguments. A decomposed `e` plus an accent
  counts as two characters.
- `AgentHooks` now converts standard messages by default. Preparation hooks
  await `PreparationEvidence::emit_event` to honor the run's listener order.
- Agent subscribers receive message lifecycle events for new user input,
  assistant block updates, tool results, and aborted partial replies.
- The built-in Vertex ADC owner acquires a token for each logical call.
  Injected ADC owners retain their configured token reuse policy.
- Codex selects a fresh WebSocket at 45 minutes of connection age. Both
  transports use the explicit session ID for `x-client-request-id` and send
  positive output limits on models that support them.
- Synchronized the 43 built-in provider catalogs with the Pi 1.6.1 SDK release,
  including limits, reasoning levels, base prices and cache pricing tiers.
  Qwen plans use the published regional endpoints and prefer plan-specific
  API key variables, with the existing regional keys as fallbacks.

### Fixed

- Parallel tool completion notifications no longer block other tools when an
  asynchronous subscriber waits on a later completion. Completion delivery
  remains serialized before tool-result messages and turn finalization.
- Agent uses decoded grammar input for Responses preview redaction. JSON and
  RPC compare long shared prefixes in blocks when producing tool argument
  updates.
- Full Agent listeners reuse unchanged redacted argument previews
  and preserve already canonical single-string previews after validation and
  redaction.
- Streaming long tool arguments reuses the Agent's compiled redaction rules
  and skips reparsing open JSON objects on the public event path.
- Faux deferred submissions select any declared model on the API and preserve
  its identity through fetch. Remote cancellation verifies the original
  job's model before touching it.
- Responses shares the incremental argument prefixes of grammar and function
  tools when they interleave. Grammar previews retain a valid JSON wrapper
  throughout the stream. Agent fan-out redacts the shared tool update once,
  and compact JSON output skips the cumulative assistant event snapshot before
  serializing a delta.
- Responses uses the indexed argument completion frame and keeps the tool
  identity established at item start. Truncated tools retain both known IDs
  for replay. Anthropic, Bedrock, and Pi Messages reject tool-use terminals
  with an unfinished tool block.
- Agent cancellation preserves the requested model identity before a response.
  On OpenAI Chat turns, Agent closes visible display blocks and retains usage
  received in trailing frames before the call stopped.
- Agent turns use the same neutral request defaults as `Models::stream_simple`,
  including the Anthropic thinking-budget fit. Prepared stream failures retain
  the requested provider, model, and API when the adapter returns no message.
- Telemetry uses UTF-16 order for tied trace IDs and cursor boundaries.
  Rendering preserves input order for tied starts and uses Pi's numeric
  spelling and microsecond rounding. Stored errors without details omit the
  `error` field and still accept previously stored null details.
- Built-in Codex OAuth token exchanges use the registered model client's
  proxy and trust configuration. They disable redirects and omit the model's
  TLS client certificate.
- The built-in Codex route owns WebSocket and fallback resources through
  `Models`. Cleanup closes the selected pool connections, and a finished
  producer can deliver its queued terminal without cancelling the call.

- The default TLS client loads all 150 bundled Node roots. Z.AI Coding CN
  connects with its regular credential and the default TLS configuration.
  Empty additional CA inputs are rejected on every call.
- Replacing providers releases detached session namespaces after their
  cleanup is confirmed. Re-registering a Faux handle shares one namespace.
- Pending Faux value replies release the submission context after returning
  a deferred handle. Fetching the value uses the cache at the time of fetch.
- Codex closes a pooled WebSocket and releases its continuation after five
  minutes idle. Session cleanup joins any idle Close exchange already in
  progress.
- Codex retains up to 64 idle WebSockets per resource namespace. Its SSE
  fallback records expire after five minutes and fit within 1,024 sessions
  and 1 MiB of session keys. Evicted or cleared sessions can reconnect.
- Codex uses the supplied retry budget after falling back to SSE, with
  a frozen full request and cancellation while waiting for headers or backoff.
  Recognized quota failures end the call. Same-identity replay preserves
  completed text item IDs and phases.
- Codex routes interleaved text and refusal deltas to their own public content
  blocks on WebSocket and SSE. Completion events follow item completion order,
  and transcript replay keeps the original message order. Missing account IDs
  and managed headers returned by a transform fail before the payload callback.
- Codex replays legacy text IDs and structured phases and generates stable
  text item IDs for unsigned or foreign history. Explicit uncached WebSocket
  calls preserve the last cached continuation on their connection.
- Codex WebSocket accepts a single leading UTF-8 BOM in text and binary JSON.
  Empty messages are skipped without extending the application idle deadline.
- Faux prompt caching expires after five minutes and retains up to 1,024
  sessions and 8 MiB of prompt and session-key data per provider. Scoped and
  global session cleanup now clear matching prompts.
- Selected providers fetch catalogs concurrently. Independent in-process
  refreshes publish as each provider finishes and retain completed updates on
  cancellation. File-backed and aggregate-source refreshes commit snapshots.
- Native Mistral chat reports a start after accepted response headers, reads
  the final SSE frame at EOF, and calculates usage costs from the selected
  model. Empty session IDs omit automatic cache keys and affinity headers.
  Native calls honor client identity and nullable header options.
- Pi Messages honors client identity and nullable header options, reads
  multiline SSE data and the final frame at EOF, and retains the gateway's
  terminal usage and cost. Replay keeps tool changes and the assistant usage
  and cost fields in the Pi transcript envelope.
- Copilot chat derives the initiator after system message folding and protects
  its managed headers across request callbacks. Copilot Messages sends the beta
  query and Bearer token. Copilot Responses preserves image tool outputs.
  A 401 or 403 on stored Copilot OAuth carries the typed revocation result.
- Chat adapters retain recognized context-overflow signals in safe failure
  summaries, including HTTP 413 on the supported wires and Bedrock
  validation failures. Similar codes such as `not_request_too_large` stay
  outside the overflow match.
- Responses reserves `Length` for incomplete responses with an output-limit
  reason. Content filtering and an absent reason produce an error with the
  terminal response ID and reported usage.
- Context budgets count tool declarations in their model-facing shape, use
  compact JSON for finalized tool arguments, and count redacted reasoning
  by its placeholder. Raw arguments and encrypted reasoning remain available
  for replay.
- Chat Completions and Responses choose sampling defaults from the effective
  reasoning level. Chat Completions resolves thinking budgets against the
  model cap when the request omits the wire limit, and inherits custom high
  budgets for extended native effort when no level-specific budget is set.
- Simple Anthropic Messages calls fit token-based thinking into the resolved
  output limit and use the caller's requested level for its default budget.
  Anthropic forwards a string `metadata.user_id` supplied by the caller.
- HTTP response observers preserve Latin-1 values and repeated header fields.
- Replay keeps later tool additions in order after an addition-only route
  folds an earlier removal or replacement. Native Responses routes anchor
  initial and replacement declarations and announce removed tools.
- Cross-provider Chat replay keeps packed call and result IDs synchronized.
  Responses restores completed call items and same-model namespaces.
  Replay removes foreign thought signatures from the projected history.
- Anthropic preserves native system section updates and keeps text around
  split error-result images in order. Collapsed system history keeps the
  first system message's timestamp.
- OpenRouter Chat recognizes upstream finish reasons and delivers a stream
  failure for empty stops that report an upstream failure. Legacy Chat
  Completions `end` and `function_call` values map to stop and tool use.
- The shared OAuth loopback callback renders escaped UTF-8 pages with
  caching disabled. Browser failures retain a local, credential-free message.
- Built-in Bedrock uses the model catalog's region when the AWS configuration
  supplies none. Multi-protocol built-ins select the route's catalog base URL.
  The OpenRouter profile publishes its factory URL and the OpenAI Codex profile
  uses its published display name.
- Cloudflare Workers AI and AI Gateway expand account and gateway placeholders
  in custom chat base URLs using the selected credential scope.
- The coding agent lists and selects the bundled Anthropic models offline
  while retaining legacy IDs. It accepts `ANTHROPIC_AUTH_TOKEN` as a raw
  Bearer credential and lists Bedrock models with `AWS_BEARER_TOKEN_BEDROCK`.
- Built-in Anthropic Messages calls use the beta endpoint query. Simple
  Messages and Codex calls send the provider's reasoning-off fields for
  models that support switching reasoning off.
- Radius simple calls preserve omitted output limits and use the call-scoped
  `PI_CACHE_RETENTION` setting. Explicit cache retention takes precedence.
- Models dispatches native chat adapters by provider and API. Typed routes
  keep sibling models visible and dispatch ordinary and Agent calls by the
  record's exact API ID when supplied. Setup failures retain the requested
  provider, model and API identity even before the adapter starts.
- Agent delivers steering queued by an initial prompt or tool declaration
  listener in the first model request.
- Built-in chat calls use the request-scoped environment during credential
  selection. Simple calls reserve room for differences in provider token
  estimates. OpenAI Completions honors the explicit
  `requiresToolsWithToolHistory` compatibility setting.
- Keep terminal picker filter text out of the next prompt.
- Parallel tools now emit completion notifications as results arrive. The
  model's call order still determines history and the next request.
- Catalog models without reasoning expose only the off level. Chat routes
  that require non-null assistant content send an empty string for tool-only
  turns. Built-in Chat Completions models use the published instruction-role
  defaults when an explicit model override is absent.
- OpenAI Decisions reports response headers on every attempt before reading
  the body and splits cache reads and writes from ordinary input usage.
- System One and llama.cpp completion observers receive each response head
  before body acquisition. System One preserves response IDs, cache buckets
  and OpenRouter billed totals. Image-capable Cloudflare records use the
  model's default image format when compatibility settings are absent.
- llama.cpp classifier label IDs are isolated by resolved credentials.
  Concurrent lookups share successful tokenizations and can cancel independently.
- OpenRouter Images reports rejected responses before retry and backs off
  after timeouts. It ignores malformed image data URLs and retains response
  IDs and known costs when the first-choice response shape is invalid.
- OpenRouter Images observes empty successful HTTP responses before returning
  a shape error. Malformed image lists retain the output decoded before the
  error, the response ID, and known accounting.
- OpenRouter account personalization keeps known input and output prices and
  their tiers when the provider omits optional cache rates.
- Copilot login and refresh save account classifier IDs separately from chat
  picker IDs. Availability reads honor both lists offline from one credential
  snapshot. Standalone `opi-ai` also writes the classifier list to `auth.json`.
- Copilot's model list, terminal picker and RPC model switches filter the
  merged public catalog with the current account's stored chat list.
- Copilot respects Pi's refresh margin while storing the service expiry.
  Personal accounts with no proxy hint discover models at the Copilot API
  host after exchanging the token. Enterprise URLs are normalized to their
  hostnames.
- Streaming OpenAI Responses includes the selected catalog's pricing in
  reply usage when the provider reports enough information to compute it.
- Codex emits one start event across WebSocket recovery and SSE fallback.
  A mid-stream disconnect ends the current call with its partial response
  and sends later requests in that session over SSE. Cancelled attempts and
  attempts rejected for missing context or connection limits use a bounded
  WebSocket Close exchange.
- Tool argument normalization truncates finite numeric strings for integer
  fields before validating and authorizing the result.
- Agent delivers progress before its result hook and includes the proposed
  arguments in progress events. Ordinary execution errors can pass through
  the result hook while evidence keeps the original failure.
- Strict tool projection rejects untyped nodes and admits bare enumerations.
  Gemini and Vertex honor explicit strict capabilities and project string
  and numeric constants as enums. Anthropic sends its supported root object
  fields. Bedrock skips strict projection when tool choice disables tools.
- Responses keeps line breaks between tool result blocks and carries tool
  images when the model accepts images. Chat Completions, Responses, Gemini,
  and Vertex follow their wire-specific empty result conventions.
- Tool argument conversion follows admitted reference targets and preserves
  the original input for replay. Arrays with a common item schema can wrap
  a converted single value, and failures report every applicable path without
  echoing argument values.
- Offline Schema resolution distinguishes file drive authorities and handles
  opaque URI fragments consistently. Unknown type names match no JSON value.
- Standalone Schema errors render declared literals and numeric bounds in
  Pi's diagnostic form. Coercion keeps the enclosing reference context and
  reuses recursive conversions across rejected union arms.
- Schema type arrays use the recognized members of a mixed declaration.
  Compilation reports invalid child schemas inside active `properties` maps.
  Draft 7 object conversion reports invalid `patternProperties` regexes beside
  a `$ref` when conversion first visits them.
- The Schema `iri` format uses UTF-16 code units for the 2,048-unit
  IPvFuture host substitution cutoff.
- Schema validation keeps 2020-12 evaluated property names and item indices
  at their own instance locations. Conditional and dependent subschemas apply
  `unevaluatedProperties` and `unevaluatedItems` to their local annotations.
  Closed shapes check property names even when the instance and schema have
  the same number of keys.
- Anthropic, OpenAI and Azure chat callbacks observe rejected HTTP attempts
  before retry. Gemini and Vertex report failed statuses with empty headers,
  retain prompt-block context and deliver native tool argument deltas.
- Bedrock retains interleaved blocks and wire usage totals. A Smithy error
  frame can end a call after `messageStop`, preserving partial output.
- HTTP proxy bypass lists honor destination ports. Mistral and Pi Messages
  use incremental tool argument previews and retain final parse failures.
- Anthropic, OpenAI Chat and Responses, and Azure Responses deliver text
  from an in-flight frame if its raw callback completes as the call is
  cancelled. OpenAI Chat also ends open display blocks before reporting
  cancellation.
- Bedrock failures retain the service request ID. Azure resource bases
  resolve to `/openai/v1` and preserve queries and ports on configured
  `/openai/v1` endpoints.
- Azure Responses derives its prompt cache key from the session ID. The
  model's `promptCacheKeyMode` and the request's cache opt-out control
  key generation.
- Ordinary Responses honors `auto`, `enabled`, and `disabled` prompt cache
  key modes. The request cache opt-out suppresses generated keys and headers.
- Ordinary Responses applies explicit route, model and call affinity values
  in Pi's order. Latin-1 header values use single-byte HTTP fields. Values
  that cannot be encoded fail locally after the payload callback.
- Resolver-backed native Responses calls use the same header-option
  precedence as simple calls.
- Ordinary Models chat spans record the requested reasoning level. The
  scheduled simple call applies the provider's supported level after the
  initial cancellation and option checks.
- OpenCode Zen and Go Responses give explicit headers priority over the
  generated session value and restore the value when the Models transform
  omits the field. Explicit removal still clears it.
- OpenCode Zen and Go apply the same session default and fallback on Chat
  Completions, Anthropic Messages, and Gemini. The Messages route sends the
  beta query. The adapters apply the pinned SDK's header encoding rules.
- Anthropic Messages uses the Pi 1.6.1 subscription User-Agent and sends
  payload beta options in `anthropic-beta`. Workload federation combines its
  OAuth beta with requested features. Explicit cache opt-out suppresses
  generated Anthropic affinity.
- Anthropic workload federation uses HTTP/1.1 for token exchange and Messages.
  Grants follow bounded same-origin redirects and reject changes of origin
  before forwarding credentials.
- Anthropic Messages accepts model and nullable call beta options. The
  resolver-backed header transform runs before those options become the
  payload feature list, and the final payload list takes precedence on the wire.
- Anthropic-only custom providers accept configured `anthropic-beta`. Models
  applies resolver, provider, model and call values before the header transform.
- Anthropic Messages sends payload `user_profile_id` and `workspace_id` as
  headers, with payload values overriding defaults. Invalid payload values
  fail before any request.
- Anthropic Messages moves a payload's deprecated `output_format` into
  `output_config.format`, preserving the other settings. Supplying both
  formats fails before credential exchange or generation.
- Anthropic Messages moves the conversation cache marker to the eligible
  final input block, sends an explicit tool-result failure flag, and holds
  the top-level managed effort at low.
- Built-in Bedrock discovers the standard AWS SSO cache and applies the
  selected model proxy to STS, SSO and OIDC. Vertex ADC follows ambient
  proxy settings and bounded same-origin token redirects.
- Vertex ADC uses CONNECT for proxied HTTP credential URLs as well as HTTPS.
- Vertex Express and ADC send complete model resource names from the API
  version base on the configured host.
- Built-in Vertex reads the gcloud ADC file from `CLOUDSDK_CONFIG` and
  honors the host's `GOOGLE_VERTEX_BASE_URL` when no custom collection is
  selected. An Express key in a saved record comes from its key field.
  Ordinary generation rejects Live API ephemeral tokens before sending.
- Vertex ADC honors an explicitly empty `NO_PROXY` alongside lowercase
  `no_proxy`. Built-in Bedrock uses the host's `AWS_MAX_ATTEMPTS`, then the
  selected AWS shared profile's `max_attempts`, to set the model attempt
  budget. A model TLS certificate rejection ends acquisition on the first
  attempt.
- Manually registered Bedrock chat APIs honor the provider's attempt budget
  for native, direct and simple calls. The simple route forwards its existing
  attempt to the wire adapter, with one budget per call.
- Built-in Bedrock honors `AWS_RETRY_MODE` and the selected shared profile's
  `retry_mode`. It uses the published Pi 1.6.1 Smithy backoff constants.
- Bedrock chooses the first supported retry header in the response sequence.
  An invalid first header or repeated `x-amz-retry-after` in that slot leaves
  the jittered backoff in effect. Repeated `retry-after` fields use the first value.
- A rebuilt Bedrock strict-tool command uses a fresh invocation ID and
  waits for the existing adaptive limiter. Bedrock retries also classify
  known RestJson error names from the body after checking the response
  header. Unknown error names and response text stay out of public errors.
- Agent preserves Bedrock's Smithy retry strategy within the caller's
  attempt limit. Bedrock recognizes modeled strict-tool validation replies
  from gateways, including HTTP 422. Anthropic includes the downgrade
  diagnostic when a rebuilt request fails before its stream begins.
- Bedrock native calls use the selected Claude model's output limit when the
  caller omits it. SDK cancellation during retry backoff preserves the strict
  tool downgrade diagnostic if the rebuilt command has already been sent.
- Bedrock native options can send explicit empty request metadata. Guardrail
  stop errors retain the raw reason and trailing usage. Adaptive Bedrock retries
  wait for backoff, then acquire a send token using the current limiter clock.
- Anthropic and Bedrock remember strict-tool limit rejections for the session.
  Later calls send preferred tools without strict mode on their first request
  and keep required tools strict. Session cleanup restores the configured
  preferences for subsequent calls.
- The coding-agent runners await model resource cleanup for the session they
  close. Reopening that session starts with its configured strict-tool
  preferences. Library callers can await `close_session()` after their last turn.
- TUI session replacement releases the outgoing session's model resources
  before the next prompt. RPC waits for the last adopted session's resources
  after a forced task abort.
- The coding agent awaits `session_shutdown` handlers before releasing
  session resources on quit, switch and fork. On exit, it waits for writes
  admitted by the active runtime's authentication calls to finish or fail.
  A replacement starts a fresh wait scope over the same credential store.
- The interactive CLI exits after the active session settles and the terminal
  is restored, even if a replaced session still has a blocked keychain write.
- Freedesktop Secret Service credential operations and connection shutdown run
  outside the async executor, fixing nested-runtime crashes in OAuth storage.
- RPC completes session shutdown when writing a final run event or summary
  fails, even when the command input stays open.
- Radius login responds to cancellation during method selection and browser
  discovery.
- Radius browser login waits for the token exchange before returning its
  callback page. An exchange failure returns HTTP 502 with a redacted page.
- Cancelling the Radius browser exchange returns the same redacted failure
  page. Radius login retains granted scopes in SDK credentials and in the CLI
  file. ChatGPT and Radius browser token requests ask for JSON responses.
- OpenRouter browser login waits for the key exchange and decodes the callback
  code before sending it. Cancelling a pending exchange closes the callback
  and leaves the saved credential in place.
- Radius normalizes HTTP(S) login links and rejects invalid links before
  presentation. Its OAuth reuse and explicit validity checks include the
  60-second refresh margin while keeping the actual token expiry in storage.
- Radius catalog refresh reuses OAuth credentials until the gateway's
  60-second expiry margin and waits for a successful credential write before
  fetching with a rotated token.
- A pre-cancelled OAuth login returns before the Anthropic, Codex and
  Copilot prompts or the ChatGPT and OpenRouter callback setup.

## 0.8.4 - 2026-11-24

### Breaking Changes

- The CLI now sends `openai:` requests to OpenAI Responses. The bundled model
  catalogs have been refreshed against Pi 1.5.0. Use `opi --list-models` to
  find replacements for retired model IDs in your configuration.
- Use `google:`, `google-vertex:` and `amazon-bedrock:` for Gemini, Vertex
  and Bedrock. On Azure, replace `providers.azure.deployments` with
  `AZURE_OPENAI_DEPLOYMENT_NAME_MAP` when deployment names differ from model
  IDs. On Vertex, remove the provider's `models` list and select a catalog ID
  in `defaults.model`. [CLI provider configuration](crates/opi-coding-agent/README.md#providers)
- In `opi-ai`, migrate from `ProviderCollection` to `Models`. Chat completion
  returns `Result<AssistantMessage, CallFailure>` with partial output on
  failure. Ordinary chat calls start at construction on the current Tokio
  runtime and continue if the handle is dropped. Use the request's cancellation
  token or `call.abort().await` to stop one.
- Custom providers now receive system instructions, messages and tools together
  in `Request::context`. Build it with `normalize_context`. Agent tools now
  receive the normalized arguments approved by the tool authorizer.
  [Context and tools](crates/opi-ai/README.md#context-tools-and-continuation)
- With `default-features = false`, `opi-ai` now builds the core SDK. Enable
  `builtins` for the bundled catalog, network adapters and authentication, or
  select individual provider and transport features. SDK callers that rely on
  proxy environment variables can opt in with `.proxy(proxy_from_env())`.
  [Feature profiles](crates/opi-ai/README.md#feature-profiles)

### Added

- The SDK adds native Mistral Conversations and Pi Messages adapters, OpenRouter
  image generation, typed classification, and handles for polling or cancelling
  deferred responses. [Provider reference](crates/opi-ai/docs/providers.md)
- The SDK adds OAuth flows for providers including OpenRouter and xAI.
  Bedrock supports AWS IAM Identity Center (SSO) and web identity credentials.
  Vertex supports Application Default Credentials and API-key access through
  Vertex AI Express. [Authentication reference](crates/opi-ai/docs/provider-auth.md)
- `opi-telemetry` lets embedders record request spans and metrics with an
  optional `tracing` adapter. [Telemetry guide](crates/opi-telemetry/README.md)

### Fixed

- OpenAI-compatible Chat waits for `[DONE]` or a clean end of stream before
  the agent executes proposed tools. Late errors and cancellation prevent
  execution, and late usage updates reach the final message.
- OpenAI Codex sessions can recover from repeated WebSocket connection-limit
  errors by retrying over SSE before the first provider event. After output
  starts, failures return the partial response.

## 0.8.3 - 2026-10-15

### Breaking Changes

- `opi-agent`: `AgentLoopConfig.max_turns` is removed. The generic loop has
  no intrinsic turn ceiling; embedders provide explicit budgets through
  hooks or cancellation, and `PrepareNextTurnContext.turn` is now `u64`.
  Stop hooks observe the completed turn before queues or preparation;
  preparation runs only for an already-required continuation and cannot
  itself request one. Initial steering precedes the first request, and
  terminating tool batches suppress automatic continuation without
  suppressing queued input. Complete candidate validation and atomic
  replacement remain enforced.
- `opi-coding-agent`: `DefaultsConfig.max_iterations` is now `Option<u32>`,
  defaulting to no turn-count ceiling. Explicit budgets remain product-owned
  and fail before a required extra turn; zero fails before provider dispatch
  instead of reporting an empty success. Natural completion at the
  configured limit still succeeds. Evidence distinguishes no applicable
  turn quota with the new `UnknownReason::NotApplicable` variant from a
  numeric quota.
- `opi-coding-agent`: `DefaultsConfig` adds the optional `max_output_tokens`
  field, and optional `[defaults] max_output_tokens` sets the output limit
  on each provider request independently of model capability metadata. It
  must be positive, fit the selected model's output capability and exceed
  any enabled thinking budget; zero, over-ceiling values and incompatible
  thinking budgets fail before provider dispatch. The limit survives
  retries, tool continuation and compatible model/thinking changes;
  incompatible runtime changes reject without persisting. `ConfigError`
  adds `InvalidMaxOutputTokens`, and `CodingHarness::set_model` now returns
  `Result<(), String>`, rejecting incompatible model/request settings
  before changing the active model.
- `opi-coding-agent`: local bash execution has no default deadline, matching
  Pi. `DefaultsConfig::tool_timeout_ms` and `BashRequest::timeout` are
  optional; an explicit default or per-call timeout still applies, and
  cancellation retains process-tree cleanup. External adapters require an
  explicit finite timeout before activation because their protocol requires
  a deadline.
- `opi-coding-agent`: automatic compaction now runs before model requests,
  using current context occupancy, a default 16384-token reserve, roughly
  20000 retained tokens and a real model summary. `threshold_tokens` is
  optional and explicit thresholds remain binding. Summary generation and
  atomic message/marker/Leaf commits preserve the current run, cancellation
  and turn budget; summaries inherit thinking and retry settings, omit
  image bytes and bound individual tool-result text. Manual compaction
  methods are asynchronous and RPC compaction remains cancellable. Session
  compaction markers add optional provider/model/usage metadata for summary
  accounting; older records remain readable with unrecorded usage treated
  as unknown.
- `opi-ai`: `Models::prepare_call` now resolves an omitted
  response output limit from the selected model's capacity before
  authentication and rejects default thinking budgets that cannot fit. Both
  implicit and explicit ceilings are clamped to estimated remaining context
  with 4096 safety tokens; thinking is fitted inside a reduced ceiling,
  leaving 1024 answer tokens where possible. The shared `context` estimator
  counts system/tools, images and applicable same-model usage plus new
  messages rather than lifetime usage. Direct adapters retain their
  behavior.
- `opi-coding-agent`: omitted response limits now follow model capacity
  instead of provider fallbacks or thinking-budget-plus-one. Default
  medium/high thinking budgets are 8192/16384 tokens; oversized startup
  thinking budgets leave answer room. Explicit output controls remain
  binding across model changes and tool continuation.
- `opi-ai`: `AssistantContent::Thinking` now carries an optional
  `signature`, and `RedactedThinking { data }` preserves encrypted
  continuation blocks. Rust constructors must supply the signature field;
  old unsigned serialized messages still deserialize. Anthropic streams
  retain both kinds of blocks through sessions and same-provider/model tool
  continuation. Model aliases retain the requested identity separately from
  the reported response model. Missing reported model names remain unknown
  in actual-route evidence. Exports omit opaque metadata; foreign routes
  receive only readable text.
- `opi-agent`: validated preparation supports an acknowledged external
  commit before installing context, with run-scoped summary evidence and a
  preparation-only operation. A durable acknowledgement remains the rollback
  boundary when cancellation or a later request fails. Hook wrappers forward
  the transaction methods and their single-committer declaration.
- `opi-eval`: native mode now binds every score to the selected Agent's
  same-trial work, and the native contracts move to
  `opi-eval-native-material/7`, `opi-eval-native-handoff/4`,
  `opi-eval-run-plan/2` / `opi-eval-plan-preview/2`,
  `opi-eval-native-agent-terminal/3` and `opi-eval-owned-resources/2`.
  One explicitly selected upstream job per trial runs the selected Agent
  inside the graded task environment and grades that same trial; the
  imported result must bind to the selected Agent, task and job identity.
  The former host-agent then independent default/oracle-job score path, the
  unchecked newest-job result admission, the appended `answer.txt` prompt
  glue and `run --preflight-only` are removed. Complete pinned corpora are
  independent of the per-task material map; each selected task binds its
  own native name, profile, package and immutable images, and a profile's
  task ID binds to its exact admitted upstream task name so generated trial
  IDs stay canonical. Prepare caches per-task profiles and packages, and
  both run entry paths dispatch exactly the selected tasks. Optional
  runtime packages bind the complete resource tree and executable
  entrypoint; Harbor and Pier verify and transfer the full package,
  preserve Agent output before cleanup and launch the selected connection's
  provider/model, while local preparation accepts package directories under
  `agents/<product>` and rejects resource drift. A local `runner_project`
  pins and re-verifies the installed `.venv/bin/python` interpreter and
  `.venv/bin/<runner>` console entrypoint bytes; missing or changed
  installed bytes reject material loading before any validate, plan or run
  effect and before accepting frozen plans, and preparation also pins the
  runner project source and uv environment, rechecks source identity on
  load and uses uv directly for oracle witnesses. Benchmark profile
  inventory keys include the revision so the three families share one cache
  without reporting false profile drift. Headless Opi task processes
  isolate the session keyring so the pinned client's environment-credential
  fallback can use the projected connection; Pier applies its existing
  filtered inference route only to the Agent process. Owned-environment
  evidence binds Docker containers to the exact private Compose working
  directories and verifies removal after every dispatched job, including
  upstream exit-zero failures; unconfirmed cleanup blocks successful
  sealing, and temporary `handoff.json`/`config.toml`/`models.json` are
  removed on settlement while `handoff-identity.json` preserves non-secret
  launch identity. Fresh dispatch requires the `--version` runtime
  preflight before configuration or credential projection; failed or
  unknown preflight prevents task dispatch and remains attempted, invalid
  and unscored, and preflight and task exits are distinct. material/6 and
  older manifests, terminal/2 and earlier records, and run-plan/1 plans
  require regeneration for fresh dispatch; existing sealed bundles are
  preserved read-only for offline verification, reports and verifier-only
  regrade.
- `opi-eval`: private thinking never reaches a first capture sink. A pinned
  musl capture helper (the Companion's hidden `__native-capture` mode,
  staged in handoff/4 before credentials) spawns the selected Agent through
  bounded pipes and persists only validated, privacy-projected bytes under
  both capture policies. Thinking text, declared private signatures and
  `redacted_thinking` data are removed wherever assistant messages repeat,
  private deltas are emptied preserving placeholders/indices, and
  non-private tool/native bindings stay truthful; unknown grammar,
  duplicate keys, invalid JSON, incomplete records or streams beyond the
  existing 64 MiB ceiling refuse without a native score, and opaque agent
  stderr retains only static metadata. The `opi-eval-native-capture/1`
  receipt binds the retained digests, the host re-verifies those bytes
  before any terminal completion, client message, seal or bounded partial
  copy (`opi-eval-partial-capture/2`), and untrusted captures never cross
  into sealed exportable evidence.
- `opi-eval`: the native host credential stage is private before the first
  secret byte: the per-trial integration directory is created exclusively
  with mode 0700 and the staged config/handoff files with mode 0600,
  independent of the caller's root permissions and umask; a preexisting
  directory, file or link target refuses fail-closed instead of being
  reused.
- `opi-eval`: every run freezes its complete report identity under
  `opi-eval-run-control/2` before its first effect - the resolved experiment
  contract and admitted integrity record join the identity, selection,
  corpus and planned-trial bindings - so offline recomputation preserves
  unstarted trials even when no trial sealed, and drifted control bytes
  refuse publication. Trials seal a `control/settlement.json` record of the
  runner's final classification; the offline report consumes it for outcome
  classes instead of re-deriving from stderr tokens or process exits.
  Graded trials (including valid native zero and benchmark-defined Agent
  timeouts) form the per-benchmark metric denominator with its own
  definition and no cross-benchmark average, while
  provider/access/identity/infrastructure/invalid-grading failures stay
  attempted-but-invalid. Published reports gain coverage counts (`corpus`,
  `selected`, `planned`, `attempted`, `valid`, `agent_failure`, `invalid`,
  `unexecuted`), the `full|subset` scope label, repetition control pairs
  (`consistent|divergent|incomplete`) and a protocol-group guard (an edge
  pairing two subjects of one product never carries a paired claim;
  single-subject reports need no artificial comparison edge). Repeated
  reconstruction over identical sealed inputs is byte-identical.
  Normalized reports and reporter identity move to
  `opi-eval-normalized-report/2` / `opi-eval-reporter/2`; binary native task
  outcomes keep their benchmark-specific meanings, and native test-case
  `passed / total` is a separate per-trial observation with raw provenance
  and explicit unknown reasons. Native regrading emits
  `opi-eval-native-regrade/2` / `opi-eval-regrade-record/2`: the offline
  `regrade --root --native-material --out` entry verifies every source
  bundle, requires preserved Agent artifacts to still digest to the sealed
  verifier-input identity, re-grades them with the pinned verifier in fresh
  trial-owned environments without spawning an Agent, resolving a
  credential or contacting a provider (network-requiring verifiers without
  an offline equivalent, tampered bundles, altered artifacts, a drifted
  patch base or drifted task material reject fail-closed), and exits 0 when
  every sealed native trial regraded, 1 for typed per-trial rejections and
  2 for a rejected request (including an existing output root, which a
  regrade never overwrites).
- `opi-eval`: experiment documents move to schema `opi-eval-experiment/2`,
  and admission is fail-closed on enforceable controls. A top-level
  `connection` selects one named `[[connections]]` entry (provider, `api`,
  base URL, exact model, exactly one credential reference); remote routes
  need the explicit `[execution].mode = "live"`, requested monetary/usage
  caps reject as unenforceable, and an explicit positive
  `[execution].max_output_bytes` rejects at resolution because captured
  output stays under the fixed runtime limit. Explicit native `reasoning`
  supports `off`, `minimal`, `low`, `medium`, `high`, `xhigh` and `max`
  through both client projections; required settings need exact-client
  proof of the first request and tool continuation before dispatch, and
  required-but-unsupported controls (reasoning levels, sampling values no
  selected client can express) reject before any model effect while
  optional unsupported settings remain explicitly non-comparable. The
  native-material manifest loses the agents' fixed scripted config and
  inline credential fields: request identity is projected from the selected
  connection into each pinned client's exact configuration bytes, and new
  material requires `agents.<product>.output_control_evidence` - two
  independently observed loopback requests - whenever output limits are
  required; each admitted trial seals that proof for offline acceptance.
  File-backed Opi credentials reach the environment variable selected by
  the isolated client configuration; secrets remain private launch material
  and are removed before verifier execution and evidence export.
  `PrepareArgs` adds paired optional `--opi-source` and `--opi-commit`
  (a cold Opi build requires an explicit local repository and exact
  commit; verified warm packages and pi-only preparation need neither).
  Native `run --plan` reuses its frozen material without `--fixtures`,
  exactly one of `--config` and `--plan` is required with typed exit-2
  rejections for missing inputs, and executing into a previously claimed
  run root rejects before replacing control or trial evidence
  (`--recover` keeps its read-only meaning).
- `opi-eval`: the Python operator modules and sole configuration template
  move from the skill into `crates/opi-eval/operator/`; the development
  entrypoint is `python3 crates/opi-eval/operator/evaluate.py`, and the
  portable skill consumes a supplied `EVAL_OPERATOR` entrypoint and explicit
  private profile. New profiles use `opi-eval-operator/2` while `/1`
  profiles remain readable with unchanged model defaults. The manually
  dispatched external-lock materialization now delegates its diagnostic
  preparation and the explicit oracle-witness conformance to the shared
  local CLI and publishes `opi-eval-materialization-receipt/2` /
  `opi-eval-external-lock/resolved/2` only after both succeed, binding the
  built Companion, diagnostic config, prepare and conformance commands,
  reports and material as contained SHA-bound artifacts; a shared refusal
  publishes no receipt, and legacy `/1` receipts are rejected as read-only
  history.
- `opi-eval`: the offline local-acceptance verifier
  (`crates/opi-eval/scripts/verify-local-acceptance.py`) now requires the
  `/3` manifest contract (`opi-eval-local-acceptance/3`) with an explicitly
  selected independent expected-identity file (`--expected-identities`,
  schema `opi-eval-acceptance-expected-identities/1`). Primary evidence
  needs at least four attributable Terminal-Bench 2.1/3.0 Opi/pi trials -
  one pair per frozen task/group - with complete frozen task/repetition
  coverage; DeepSWE and unknown primary families are rejected (existing
  DeepSWE/Pier capability evidence remains, and unused Pier identity is no
  prerequisite). The verifier validates inline execution-provenance and
  freeze records, original command captures (both streams and argv bound),
  reciprocal attempt coverage and byte-bound build receipts/executables
  before Companion invocation; it rejects substituted, oracle, missing or
  fixture-only evidence, refuses an empty generic-audit success, never
  launches an Agent, reads credentials or contacts a provider, and a
  missing, malformed or mismatched source/build/command/freeze fact
  rejects without claiming authentic provenance from mutual agreement
  alone. Legacy `/1` and `/2` manifests and the weak `command_exits` tuple
  table are no longer accepted; the verification report gains the selected
  expected-file digest, approved freeze digest and an explicit
  build-causality limit. pi-only runtime plus packaging independence (no
  Opi crate dependency, no bundled corpora/graders/images) stays pinned at
  the spawned-CLI seam, and a populated dummy credential environment keeps
  the deterministic hermetic contract unchanged.

### Added

- `opi-eval`: `evaluate.py baseline --bench <id> --tasks <list|@file>`
  prepares a task-subset evaluation: the frozen plan expands only the named
  tasks, records the subset selection and its reason, and the native report
  carries `selection_scope: "subset"` with the excluded corpus remainder.
  Precision re-runs (for example provider-failure victims) no longer
  require a full corpus re-execution.
- `opi-eval`: every finished configured execution automatically exports a
  full bilingual benchmark report to the project's `docs/eval/` - locked
  identity block (provider:model, thinking/output-token controls, corpus
  commit, runner/Companion digests), coverage, the native metric, per-task
  outcome and reward tables, and for Opi candidates the paired comparison
  against the selected pi baseline - and, when the new optional
  `storage.exports` root is configured, copies the compact
  machine-evidence set to `<exports>/<evaluation-id>/` for Windows-side
  consumers. The export is best-effort: failures record a typed gap in
  `export-handoff.json` and never change execution results.

### Changed

- `opi-coding-agent`: JSON mode now writes and flushes events during the
  run, including image input, instead of buffering stdout until prompt
  completion. A dedicated writer acknowledges each line to apply bounded
  backpressure; output failures cancel the run with exit 1, and Ctrl-C
  remains observable while waiting for a slow writer. Forced termination
  retains emitted bytes without fabricating terminal events. New streaming
  runner methods leave existing explicit in-memory capture APIs and NDJSON
  schema 2 intact. The CLI allocates its one-shot future on the heap to
  avoid Windows debug-build main-thread stack overflow before provider
  dispatch.
- `opi-coding-agent`: `--json-compact` now strips redundant cumulative
  thinking, opaque blocks and tool arguments from text/thinking/tool-call
  delta updates, including signatures attached to omitted thinking
  snapshots. Full block-end and terminal messages, ordinary JSON and
  durable/model-facing thinking remain unchanged.
- `opi-coding-agent`: JSON session summaries now include observed token
  usage from failed prompts and estimate known costs from those same
  totals. Both text and content inputs count completed responses once,
  including across repeated runs and resumed history. Unknown usage still
  leaves cost unknown.
- `opi-coding-agent`: non-interactive provider stream failures append a
  summary-redacted `DiagnosticPayload` JSON line to stderr after the human
  message. Captures retain safe transport/protocol causes without exposing
  raw upstream errors; NDJSON framing, exit codes and retry behavior are
  unchanged.
- `opi-coding-agent`: startup resolves the default thinking level against
  the selected model's supported levels before dispatch, using the same
  numeric budget policy as runtime selection. Models exposing only
  low/high/max now start at high instead of rejecting medium. Explicit
  unsupported enabled-level selections remain errors.
- `opi-ai`: Anthropic HTTP streaming buffers complete SSE frames before
  decoding, preserving signed reasoning across UTF-8 and CRLF chunk
  boundaries.
- `opi-eval`: the static external lock now pins the pi coding-agent to the
  upstream `v1.0.4` tag (commit `7c10bd4337495ee613f2224843ecdf349b80d1df`)
  with its verified `package-lock.json`/`package.json` blobs and the
  `@earendil-works/pi-ai` 1.0.4 model-data archive, and the lock's tb21
  image set now binds every corpus task image (89 tasks) to its verified
  immutable manifest so a full-scope `terminal-bench-2.1` selection passes
  image preflight. Upstream removed the published `npm-shrinkwrap.json` in
  1.0.1, so the lock drops that blob and the agent builder records
  `shrinkwrap_sha256: null` when the pinned source publishes none. The
  pinned CLI surface is protocol-identical for the adapter, so the adapter,
  profile, operator template and smoke templates only retarget their
  pinned-version references; `pi:latest` still resolves to this pin at
  preparation.
- `opi-eval`: external `evaluations/YYYY/MM/<eval-id>/record.json` groups
  frozen family operations, bilingual/machine reports and native attempt
  evidence. Discovery reads JSON records, explicit read-only legacy imports
  and lifecycle receipts directly, without SQLite or a persistent query
  cache; existing `catalog.sqlite` files are ignored and left untouched.
  Queries, pinning, retirement, inventory-bound archive/GC previews,
  explicit plan application and canonical-path archive restore keep original
  seals and scores unchanged. Finished native evaluations and standalone
  comparisons apply latest-three rolling retention by Agent, benchmark
  combination, model/API/parameters/thinking and task scope; pi releases
  retain independent buckets, while Opi commits/versions and Companion
  builds do not reset counts. Pins, references, active work and unknown
  cleanup/dependencies are protected, with extra retained entries reported.
  Only owned evaluation trees are maintained; standalone output and shared
  caches remain caller-owned. Current-worktree candidates reuse verified
  eligible pi snapshots without rerunning pi, and `--bench all` uses one
  evaluation and one first-dispatch deadline across families.
- `opi-eval` skill: native reports, sealed evidence, catalogue and
  verification output stay external by default; `docs/eval/` receives a
  bilingual conclusion pair only on an explicit caller request. Native
  benchmark and six-trial operator acceptance modes select software and
  version, benchmarks and model, drive the Rust Companion through frozen
  plans, and stage privacy-reviewed evidence with bilingual reports and
  offline verification. `version=pi:latest` resolves at preparation to the
  static-lock pi pin, Opi-only benchmark runs may reuse a registered sealed
  pi baseline under identity-tuple checks with cross-run pairing disclosed,
  and omitted Opi versions select a build of the current local working tree
  with recorded commit, dirty-source and binary identities. GLM-5.3-Flash
  defaults to a 1000000-token context window and 131072-token per-response
  output limit, with exact-client control proof required before native
  planning.
- Assurance tooling: `opi-audit` accepts optional redacted `evidence_root`
  proof, checks source/client/material applicability and actual execution
  after sealing requirements, installs its independent core before
  compiling a bounded historical reference, and requires only `phase`,
  `reviewer` and `model` (remaining inputs are optional overrides).
  Remediation apply checks the exact approved plan and live audit digests
  against its committed source baseline; commits touching only the current
  Phase's fixed plan pair no longer force a HEAD reseal.
- Development tooling: implementation smoke wrappers now live in
  `.agents/skills/opi-implement/scripts/` with their tests; audit tests
  move beside their owning skill helpers, shared assurance tests move to
  `.agents/skills/_shared/scripts/`, and Eval operator tests move to
  `crates/opi-eval/operator/tests/`. Repository-wide documentation, Cargo
  cache and release artifact-audit tools retain their root `scripts/`
  entrypoints.
- `opi-eval`: local material preparation works from an independent
  directory and is fail-closed about what it freezes. `doctor --config C`
  reports Linux-engine reachability, architecture, WSL/Docker-observed
  CPU/memory/GPU/disk and every selected preparation input `prepare`
  verifies - each with its expected cache location and a present/missing/
  unknown state - with reasons on every unknown observation and no model
  started. `prepare --config C --out M` verifies the seeded local cache
  against the pinned static lock, freezes the selected benchmark, subject
  executables and every requested image identity, checks the frozen task's
  declared resource requirements against local observations (an unmet or
  unobservable requirement rejects the whole request, full scope included),
  and emits a local-origin manifest consumable by `validate` and `run`;
  local origin never manufactures GitHub provenance. Preparation acquires
  missing selected task and Dockerfile images by admitted immutable digest
  and verifies them in the selected engine; corpus preparation admits
  pinned inert metadata links directly beneath `tasks/` only when their
  relative targets are regular tracked files in the same commit; pi
  preparation verifies the model-data archive against an explicit URL and
  SHA-256 and includes the locked external runtime dependencies and Linux
  x64 esbuild binary; and the workspace-input pin matches the committed
  Cargo.lock. Material acquisition settles under a whole-invocation
  deadline with signal cancellation, bounded diagnostic output, recorded
  owned cleanup and no publication after unsuccessful settlement; every
  selected observer (engine, version, disk, GPU, context probes across
  `doctor`, `prepare`, `plan` and `run`) runs under the process supervisor
  with a finite per-probe bound, the 16 KiB capture ceiling and verified
  owned-tree cleanup, so a stalled or overflowing observer becomes a
  truthful bounded refusal instead of an unbounded wait. Selected local
  Docker Desktop storage can be observed on WSL through a bounded read-only
  probe of the already running engine namespace when engine, process,
  mount and endpoint identity agree; unavailable, remote, ambiguous or
  failed observations stay unknown, and the Linux Desktop storage gate
  admits exactly the two known exact Docker Desktop engine
  operating-system identities so the containerized backend reaches that
  observer while near-match and unknown identities stay unknown. Plan creation canonicalizes the
  accepted native-material path so a nested-output relative path loads the
  same unchanged material from any working directory. The native-smoke CI
  delegates materialization to this same shared preparation path and routes
  every CI consumer through the published per-family prepared-material map,
  keeping no independent transform or admission rule.
- `opi-eval`: selection and execution semantics are frozen and bounded
  before dispatch. `plan --config C [--native-material M] --out P`
  enumerates the pinned corpus inventory from `task.toml` metadata without
  pulling or starting images, expands `[selection]` (`scope=full|subset`,
  explicit `task_ids`, recorded `reason`, `repetitions`, optional per-task
  `seeds`; mutually exclusive with explicit `[[trials]]`) into exact
  trials, and rejects the whole request on any unmet requirement while the
  preview keeps per-task statuses for the whole inventory. The frozen
  `opi-eval-run-plan/2` file binds the embedded experiment source, material
  identity, corpus entries and exact trials under one digest; `run --plan`
  re-verifies the digest, material bytes, experiment identity and corpus
  expansion before executing exactly the frozen trials. `[execution]`
  bounds are explicit: `concurrency` is an enforced upper bound, the
  declared `max_trials` caps every resolved trial list (explicit trials,
  selection expansion and replacement) before native acquisition, root
  reservation or dispatch, and the seven integer execution bounds reject
  present non-integer values with the existing typed control error.
  Replacement runs verify and expand the original frozen plan before
  deriving fresh identities, give every actually re-executed trial a fresh
  trial ID (only the targeted comparison group carries the attempt
  suffix), and use a fresh output root; `run --recover` prints a read-only
  classification of every frozen planned trial, including unstarted
  entries. One run-level cancellation token bounds every dispatch:
  SIGINT/SIGTERM stops new affected dispatch, cancels only owned process
  trees, removes the job containers bound to each trial's private Compose
  directories plus temporary credential material, and still settles and
  renders the interrupted report with cancelled and never-dispatched
  trials as explicit missing coverage. Native jobs carry accepted Agent
  and verifier deadlines in one pinned runner configuration (bounds narrow
  each other; the Terminal-Bench 3.0 profile's whole-job deadline is
  18,000 seconds and terminal-bench-2.1's is 15,000s, covering the task's
  Agent window plus grading and lifecycle overhead; watchdog failures are
  ungraded `native-job-timeout` at the infrastructure boundary while
  benchmark-valid Agent timeouts retain their native grade). Pinned
  Harbor/Pier jobs select an owned Docker execution environment for both
  Agent and verifier stages; uncertain termination stops further dispatch
  and blocks sealing, teardown preserves shared images and neighboring
  resources, and mounted jobs write Agent output and Opi traces to the
  trial log mount before completion, retaining a bounded private diagnostic
  copy after outer timeout/cancellation without fabricating terminal
  events, grades or seals. Native Opi configuration omits
  `[defaults].max_iterations`, using the client's default loop without a
  fixed turn ceiling while native deadlines and cancellation remain in
  force. Native cleanup uncertainty and rejected execution identity cancel
  further dispatch while the failed attempt and planned missing coverage
  stay visible and valid Agent failures retain their native grading and
  continuation. Native canary detection and credential guarding cancel the
  run before another trial starts: without `--canaries`, an exact echo of the
  selected credential in any staged native export blocks sealing and never
  serializes the secret into a guard list or artifact.
- `opi-eval`: native scoring and result admission are evidence-bound.
  Scoring uses Opi's provider exit diagnostics and pi's validated terminal
  JSON, including errors reported at exit zero; terminal provider failures
  are excluded from graded denominators while recovered retries, ordinary
  task failures and timeouts retain eligibility. Grading rejects missing
  or substituted terminal product, executable digest and model identities
  before admitting a score, and result admission compares the observed
  task reference to the exact absolute dispatched task package, so a
  substituted package cannot be admitted even when recorded names match;
  a reverse consumer cross-check requires every ordinary file in a
  declared collection to be covered by the integration's terminal
  delivered observations. Result binding reads the pinned Harbor/Pier
  `jobs/<job>/<trial>/result.json` layout (a valid zero reward no longer
  fails because of a nonexistent `trials/` directory), checks Harbor's
  recorded verifier mode, resolves manifest destinations relative to the
  trial directory, and selects the configured primary reward by name so
  Pier's auxiliary test metrics stay separate from trial scores. Sealed
  native Agent timing records an explicit unknown reason when Agent-only
  duration was not observed; offline reports retain bound unsealed
  failures in attempted and invalid coverage without scores or verified
  status, and reward provenance names the exact sealed trial result.
  Offline regrade loads only the products bound by verified source trial
  identities (pi-only and Opi-only material allowed), orders task-package
  manifest entries by relative path to match sealed digests, rejects
  linked trial entries including Windows junctions, and starts verifier
  processes with only their validated material environment so ambient
  provider credentials never reach them. Full-selection reports use the
  frozen corpus task count for selected coverage, and offline native
  comparisons retain unsupported sampling as non-comparable while
  requiring sealed, bound output-control evidence for requested output
  limits. Local acceptance resolves each subject's product from its sealed
  experiment instead of fixed subject names and binds provenance to the
  admitted material: the preserved inventory is mandatory and path-unique
  with exactly one material entry per trial family, family identities
  derive from the admitted lock bytes with the operator identity cache as
  corroborating evidence, and coordinated substitutions, duplicates,
  cross-family bindings and missing or tampered inventories reject.
- `opi-eval`: Terminal-Bench 3.0 and DeepSWE v1.1 native scoring run
  through their declared task handoffs. TB3 uses the separate-verifier
  handoff: the task's `task.toml` lifecycle is parsed and bound into every
  native dispatch (multi-step tasks, disabled verifiers, verifier collect
  hooks on the Harbor route and non-Linux tasks reject before any verifier
  spawn), and only declared artifacts cross into the fresh verifier -
  undeclared, missing, uncollected or substituted collections reject.
  DeepSWE uses the committed-patch handoff: the Pier task's collect hook
  extracts the committed patch beyond the task's base revision and the
  pristine no-network verifier grades exactly that patch (an empty nop
  patch still collects and grades zero); the bound job must record the
  declared lifecycle with the same base revision and image. The sealed
  bundle records the verifier-input identity (`native/verifier-input.json`)
  with the digests of exactly the collected bytes.
- `opi-eval`: the scripted provider serves all three admitted protocols
  (Anthropic Messages, OpenAI Completions, OpenAI Responses) with the same
  deterministic tool loop, model-keyed terminal failure scripts
  (`auth-fail`, `rate-limit`, `retry`, `protocol-error`) and authentication
  evidence in its request log. Agent adapters classify typed terminal
  provider causes from each client's own evidence (including a JSON error
  at exit zero for pi) without speculative parsing, and the pi native
  terminal importer classifies all three exact pinned protocol-truncation
  messages as `provider-protocol-error` with failed outcomes at client
  exit zero. The upstream oracle is an explicitly selected conformance
  diagnostic (`conformance --case oracle-witness`; the incorrect
  `nop-witness` grades zero), never a prerequisite silently run by `run`;
  oracle/nop diagnostics select the pinned native runner's registered
  Agent name, and native oracle/nop conformance witnesses verify exact
  owned container cleanup before reporting, including setup failures and
  timeouts.
- `opi-eval`: native trials seal one interpretation per trial: valid native
  grades (including zero scores and benchmark-valid timeouts) keep their
  native metric, terminal provider/access/adapter/identity/infrastructure
  failures preserve attempted coverage without an Agent score, and rejected
  result admission keeps truthful private diagnostics while refusing
  scoring and export.

### Removed

- `opi-eval`: the legacy `docs/eval/evidence-roots.jsonl` index; its 2026-09
  era records stay in Git history and are referenced as prose by the
  historical audit documents. `docs/eval/README.md` now documents the
  automatic report export workflow instead of the registry.
- Repository: removed the top-level `examples/` package skeletons, their
  manifest smoke tests and the accompanying `docs/extension-examples/`
  documentation. Extension behavior tests remain self-contained under
  `crates/opi-coding-agent/tests/`.

### Fixed

- `opi-eval`: the pinned pi 1.0.4 client is admitted end to end. The pi
  stream importer binds real retry shapes honestly instead of rejecting
  them as `import-unsupported-schema` (the opaque `entry_appended` context
  prune between `auto_retry_start` and the retried `agent_start` is
  tolerated, a recovered chain may be followed by a new retry chain whose
  attempt counter restarts, and an exhausted chain settles as
  `agent-provider-failure:connection`), the native capture helper admits
  the pinned 1.0.4 session-stream shapes (built-in-MCP prompt `sections`,
  tool-change lists, `responseModel`/thinking-level/`rawStopReason`/
  diagnostics fields, `textSignature`, redacted thinking, `role:
  "toolResult"` messages and the declared `toolCall` shape; private
  thinking text and signatures still redact and anything undeclared still
  refuses), and the operator, native projections and Harbor/Pier launches
  accept the complete 1.0.4 thinking-level enum including `max` (integer
  sampling inputs normalize to the Companion's float contract, and a
  lowered OpenAI effort rejects exact-client evidence). Native capture
  stderr admission is whole-record instead of substring-based: an agent
  stderr record is retained only when it is exactly one validated plain
  provider summary or the pinned structured Opi stream diagnostic parsed
  through its closed field set, and everything else keeps the whole stream
  opaque with zero retained bytes.
- `opi-eval`: Harbor/Pier deadline, teardown and settlement paths stay
  bounded and honest. The Agent deadline termination stops only the owned
  Agent launch: an integration-private wrapper launches the selected Agent
  in its own job process group, records its PID with kernel start
  identity, authenticates it on deadline, collects the owned descendant
  set and kills every owned group, while the first-sink capture helper
  survives in its own group and finalizes a genuine sanitized receipt so a
  benchmark-defined Agent timeout keeps its native reward. The
  owned-environment teardown settle bound rises from 15s to 120s, the
  terminal-bench-2.1 whole-job deadline rises from 900s to 15,000s (the
  old outer timeout killed full-window agents before the task-declared
  verifier could grade them), and agent-phase settlement is shielded and
  always publishes the terminal observation (the stop-path bound rises to
  60s, and cancellation yields an honest terminal with an unobserved exit
  that settles one evidence-invalid trial instead of stopping the run).
  Runtime-preflight and capture-helper probes retry once when the
  docker-exec transport returns an empty marker frame, and owned-environment
  cleanup uncertainty reflects the observed final state: the
  post-teardown residue check is the cleanup authority, a transient
  teardown failure is tolerated and its earlier marker removed when it
  confirms no resources remain, while observed residue, a pre-existing
  marker from another phase or a failed settle still marks cleanup
  uncertain. The integrations record an honest `unreadable` capture
  summary when the first-sink receipt is absent or unparseable instead of
  `null`, keeping the trial a settled evidence-boundary invalid while the
  run continues.
- `opi-eval`: honest no-score native shapes bind instead of aborting runs.
  The agent/verifier-timeout `Unknown` reward binding applies only when
  the verifier produced no result; an agent timeout whose verifier still
  ran and scored keeps the normal reward path. An agent-timeout job whose
  pinned-runner stats carry an empty-reward eval entry attributed to the
  exception, and a job whose agent or verifier timed out while the runner
  wrote no eval stats, bind the same honest `Unknown`
  (`agent-timeout`/`verifier-timeout`) after the full identity checks.
  A binding `task-not-observed` failure (an honest setup refusal with a
  bound identity, such as a runtime-preflight transport failure after all
  retries) settles at the Infrastructure boundary, invalidating one trial
  while the run continues; every other binding token still means identity
  or provenance corruption and stays integrity-fatal.
- `opi-eval`: offline reports and plans derive facts from sealed evidence
  and typed rejection instead of miscounting or crashing. Offline report
  usage facts derive from actual known token measurements in the sealed
  trajectory instead of sealed-artifact presence (a manifest whose
  measurements are both unknown reconstructs an honest
  `usage-not-measured`), `run` completion and offline `report`
  reconstruction require every planned trial to have a valid graded
  outcome (a single-subject run whose only trials are invalid executions
  exits 1 and reconstructs incomplete, while valid native zero scores,
  benchmark-defined Agent timeouts and no-edge single-subject success stay
  completed), offline native comparisons validate sealed exact-client
  reasoning evidence for the first request and tool continuation, the
  Terminal-Bench 3.0 and DeepSWE production profiles bind their selected
  tasks' actual package bytes and lifecycle metadata, non-live connection
  admission parses the actual HTTP(S) URL host before applying the
  loopback allowlist, selection expansion checks trial cardinality,
  vector storage bounds and the declared `max_trials` before allocating
  trial records (oversized repetitions return a typed rejection instead of
  an allocation abort), and `regrade` resolves its requested fresh output
  through the canonical nearest existing ancestor before any effect and
  rejects outputs contained in the canonical run root, including through
  missing parent chains and symlink aliases.
- `opi-eval`: retained-evidence maintenance stays reviewable. Manual
  maintenance plans bind selections by inventory digest instead of
  embedding per-file inventories (plans shrink from 100+ MB to kilobytes),
  the reference scan skips staged upstream subtrees (`families/*/cache`,
  `builds`, `material/packages`) so oversized runner registries and
  uv-installed hardlinks no longer mark real evaluations permanently
  unreadable, and purge tolerates staged hardlinks and symlinks (archive
  still refuses them).
- `opi-eval`: the offline acceptance verifier follows sealed settlement
  truth. A benchmark-valid Agent non-zero exit or task timeout - including
  a timeout tail without a final AgentEnd after a completed provider/tool
  loop with its matching native task exception - counts among the required
  execution trials, while provider, authentication, infrastructure,
  preflight, undispatched and invalidly graded terminals remain ineligible.
  Real acceptance requires sealed live first-connection evidence and
  matching native client observations; internally consistent fixture
  trials and loopback control probes cannot establish it. Offline local
  acceptance checks the current Opi boolean thinking-level map and
  thinking block (including disabled thinking, and pi's omitted
  level map when reasoning is off) and interprets Opi's native
  `Anthropic` API value and pi's `anthropic-messages` value for the first
  connection, retaining exact provider/model and settled tool evidence
  requirements.
- `opi-eval`: execution-blocker repairs from the six-trial acceptance
  re-run (audit gap P19-AUD-001). (1) `build-agent-artifacts.sh` now builds
  the Opi agent for the host-arch musl target (statically linked,
  fail-closed check) so it loads inside pinned task environments whose
  glibc predates the build host's. (2) The binary-local native capture
  grammar admits the current product stream: the `session_header` opener
  (schema_version 2), session-level `AutoRetryStart`/`AutoRetryEnd`, the
  inner `QueueUpdate` envelope, and `--json-compact` delta events that
  legitimately omit the cumulative `partial` snapshot; private thinking
  deltas are still emptied. (3) `verify-local-acceptance.py` admits a
  graded `agent-outcome-not-success` terminal (clean agent-side stop such
  as a `max_tokens` end) exactly as the Companion's own settlement
  vocabulary does, and accepts per-family control blocks so acceptance
  runs whose primary sources prescribe different sampling/output protocols
  per benchmark stay verifiable. (4) The Harbor/Pier integrations copy the
  capture receipt out through the daemon in the mounted case: the live
  bind mount leaves the helper's files owned by the container user with
  mode 0600, unreadable to the host terminal observation until the
  runner's post-stop chown. The locked native-smoke CI contract and the
  integration test mounts were updated in lockstep.
- `opi-coding-agent`: API-key resolution on macOS hosts without a default
  keychain (headless CI runners, SSH sessions without an unlocked login
  keychain) classifies Security.framework `errSecNotAvailable`,
  `errSecNoSuchKeychain`, and `errSecNoDefaultKeychain` failures as a
  backend-unavailable condition and falls back to the configured
  `api_key_env` variable instead of failing with `invalid provider
  configuration`. Read-only, permission, and corrupt-keychain failures
  remain hard errors.
- `opi-eval`: the Companion compiles and its test suites run on Windows
  and macOS CI again. Windows and macOS clippy and test compilation was
  restored (platform-gated imports, safe process kill paths, a portable
  sessions temp root instead of `/dev/shm`), native-material admission
  resolves macOS `/var`-rooted temp layouts to their symlink-free form,
  pinned-corpus path keys normalize to Git separators on Windows, and the
  native-driver integration suite (which requires a Linux Docker engine,
  `/proc`, and the Unix single-link capture contract) is gated to Linux
  alongside platform-honest doctor observations.

## 0.8.2 - 2026-09-05

### Breaking Changes

- `opi-eval`: active schema identities now use the `opi-eval-*` namespace,
  invariant and diagnostic codes use `EVAL-*`, and scripts, workflows,
  fixtures, and tests use capability-oriented names. The former Phase 18
  identities are rejected without compatibility aliases because the crate is
  unpublished and remains a `0.x` Independent Companion.

### Changed

- `opi-eval`: helper, verifier, native-smoke, contract-test, and CI fixture
  scripts now live under `crates/opi-eval/scripts/`, so the Independent
  Companion owns its project-specific tooling.
- `opi-eval`: completed-delivery-only baselines, seam-matrix derivation,
  rollback checks, and CI attestation assets were retired from the active
  package. Durable generic experiment coverage remains in
  `tests/experiment_contract.rs`; completed delivery evidence remains under
  `docs/snapshots/` and in Git history.
- `opi-sandbox`: its package manifest template and package, smoke, and
  package-helper scripts now live under `crates/opi-sandbox/`, so the
  Independent Companion owns its project-specific tooling.

### Fixed

- `opi-agent`: a response ending with `length` rejects its entire tool-call
  batch before preflight, hooks, authorization or execution, including calls
  whose arguments happen to parse. Ordered error results preserve normal
  stop/queue/continuation behavior so later complete calls can execute.

- `opi-eval`: regrading now fails closed when the run's trials directory
  cannot be enumerated instead of publishing an empty verified report.
- `opi-eval`: reused trial identities are now rejected from their durable
  intent reservation before staging can change the existing trial tree.
- `opi-eval`: artifact-directory and
  report-output ancestor aliases before they can redirect writes outside the
  reserved boundary, durably synchronizes the containing directory before an
  intent proof is returned, validates the complete Opi evidence graph before
  accepting an imported trace, and stages behavior-equivalent native command
  helpers for Windows hermetic runs. The Windows smoke wrapper also emits
  portable SHA-256 evidence and BOM-free JSON without assuming PowerShell
  module autoloading, and downloaded native artifacts verify without assuming
  a `python3` launcher or POSIX host path separators.
- `opi-eval`: sealed trial bundles now carry the complete retained-byte
  closure. The pre-effect intent reservation names
  every artifact identity the sealed bundle must cover (the resolved
  experiment, the integrity record, the trajectory projection, the
  normalized expected output, the agent execution streams, and the
  authority ledger), sealing enforces reservation equality against the
  staged set plus exactly the declared produced native evidence and
  requires the expected output to exist, and verification additionally
  compares the manifest's intent/settlement with the durable sidecars,
  rejects unmanifested or missing files under the sealed artifact tree,
  and keeps re-verification read-only and byte-stable. Promised agent and
  verifier artifact reads fail closed instead of being silently skipped.
- `opi-eval`: Agent-owned failures stay in the graded Agent outcome
  class. A closed failure classification now
  separates the Agent's own non-zero exit, crash, and supervisor-budget
  timeout (scored Agent outcomes that dispatch the native verifier over
  the settled workspace and pair as comparable graded outcomes in the
  Agent success/failure denominator) from actual authority-boundary
  failures (spawn refusal, cancellation, adapter/evidence rejection, and
  infrastructure), which keep their mechanical transition stops. The
  authority ledger seals the observed Agent completion class with the
  transition evidence.
- `opi-eval`: a natural child exit no longer abandons descendant
  processes. The supervisor retains whether each
  bounded stream reached EOF, probes the process-tree guard after the
  direct child exits, and runs the same terminate/verify sequence when
  descendants or inherited-pipe holders remain; cleanup is reported as
  not required only after observed tree emptiness, otherwise as verified
  tree termination or a typed termination failure.
- `opi-eval`: the DeepSWE native reward contract is enforced. Pier
  job-aggregate import accepts finite benchmark-defined
  score breakdowns such as F2P and P2P while rejecting authoritative
  `reward` values outside the native zero-or-one domain (negative, above-one,
  and fractional values) before any `u64` conversion. The DeepSWE upstream
  oracle preflight now requires an explicitly known positive native `reward`
  metric: a zero-reward reference solution no longer admits a task.
- `opi-eval`: every durable trial intent binds to the comparison edge
  that owns it. The runner resolves each trial's
  unique owning edge from its subject and the counterpart trial declared
  in the same task and group before any process effect, uses that edge as
  the durable `PairIdentity`, and rejects zero or ambiguous owners before
  Agent dispatch instead of defaulting every intent to the first declared
  edge.
- `opi-eval`: sealed provenance names the producer of every retained
  byte. Verifier stdout/stderr and the imported
  native grader reports are staged under a distinct grader source
  identity derived from the pinned benchmark adapter identity instead of
  the Agent's, and the offline headline selection requires the native
  grader role and grader source together instead of recovering the report
  by key suffix; source-role mismatches yield no headline.
- `crates/opi-eval/scripts/native-smoke.sh`: the conformance-rerun stage receipt
  reports the actual executed case count. The
  count derives from a loop counter incremented after each successful
  case instead of a hardcoded literal, and the CI contract test compares
  the declared case list with the counter path so the receipt can never
  drift from the executed set.
- `opi-eval`: offline reports derive only from verified sealed inputs.
  `opi-eval report` reconstructs trial views,
  pair coverage, integrity provenance, native rewards, and diagnostics
  from the sealed control evidence, trajectory, authority ledger, and
  manifest identities inside verified bundles - never from the mutable
  outer run report or trial receipts. A covered-byte mutation or a
  sealed-input parse failure returns a typed non-published outcome with
  a non-zero exit instead of publishing, and the `--out` path is opened
  with create-new semantics outside the run root so neither sealed
  bytes nor a prior report can be replaced.

## 0.8.1 - 2026-08-25

### Breaking Changes

- `opi-ai`: provider dispatch is collection-owned. `ProviderCollection` is the
  route/auth seam — `prepare_call` resolves one canonical `provider:model`
  route and authentication once per logical call, and every retry attempt
  reuses the frozen route/request/auth through the opaque
  `PreparedProviderCall::start_attempt`; `PreparedRoute` and redacted auth
  provenance are its only public facts. The
  `Provider::stream(Request)` entry, the `SharedProvider` wrapper, and the
  metadata-only `MetadataProvider` construction path were removed; unknown,
  ambiguous, unauthenticated, refresh-failed, fallback-disallowed, or
  wire-incompatible selections fail with typed errors before model HTTP
  dispatch, without silent provider or credential fallback.
- `opi-ai`: arbitrary `ProviderErrorSummary` construction and string
  conversions were closed; public callers must use `redacted()`,
  `authentication_rejected()`, or `from_untrusted(...)`, which does not retain its
  payload. The unreachable `CollectionError::AuthNotConfigured` variant was
  removed in favor of the dispatchable-route and typed provider-auth errors.
- `opi-agent`: `Agent` owns one durable atomic `NextTurnState` (context,
  provider:model, thinking, max_tokens, temperature). Request-transform hooks
  finish before collection-owned schema/capability validation; after a turn,
  the fixed order is prepare the candidate → validate it as a unit → atomically
  apply it → run the stop hook against applied state → poll queues. The
  append-only `AgentLoopTurnUpdate`, the unused
  `AgentHarness`/`HarnessRuntimeConfig`
  state owner, `SharedProvider`, and `Agent::add_tool` were removed. Tools are
  registered as immutable trusted `RegisteredTool`s and every execution passes
  a mandatory `ToolAuthorizer`; the pre-tool hook's authorization-suggesting
  `Allow` grant was renamed `Continue`, and missing, failed, expired, stale, or
  forged authority yields zero executions. Piecemeal Agent state setters, the
  generic state bag, and unused phase/snapshot/session harness owners were
  removed; `ContentDigest::from_hex` now validates canonical SHA-256 text.
- `opi-agent`: the storage-shaped core `TraceSink`/`TraceCollector` contract
  was superseded by the product-neutral evidence lifecycle
  (`EvidenceSink`/`EvidenceRecorder`, opaque run/turn/call and compaction
  identities, `EvidenceHealth`, immutable `FinalizedManifest`). `EvidenceSink`
  now separates `finalize_run` from `abandon_run`; evidence and manifest route,
  auth, tool, session, measurement, and terminal facts are typed, and product
  identity/reference strings use validated opaque wrappers. `RunId` is now a
  process-independent UUIDv7 serialized and parsed as its canonical hyphenated
  string rather than a numeric/process-local identity.
- `opi-agent`: `Agent` run operations and the low-level `agent_loop` now return the
  must-use `AgentRunResult` and `AgentLoopResult`, preserving actual state,
  owning error, terminal outcome, and evidence health on failure. Post-loop
  evidence/compaction uses `AgentRunLifecyclePhase`, `PendingCompaction`, and
  explicit finalize/abandon APIs. Preflight cancellation uses opaque
  `ArmedAgentRun` generations; a stale or foreign generation returns typed
  `AgentError::InvalidArmedRun`.
- `opi-coding-agent`: legacy bare-model session routes normalize only when the
  dispatchable collection proves exactly one route; missing or ambiguous
  routes keep the configured model and report typed remediation instead of
  guessing from the active provider. Direct model selection
  (`set_model`/`set_model_validated`, RPC `set_model`, and CLI startup
  validation) now applies the same unique-dispatchable-route proof to bare
  input, and a model change that cannot be dispatched is rejected before any
  durable `model_change` entry is written.
- `opi-agent`: an in-band provider stream `Error` terminal (for example an
  SSE `error` event) now fails the run with the typed, non-retryable stream
  failure instead of completing the turn as a normal assistant message; the
  partial assistant message remains visible in the run's event stream.
- `opi-ai`: every concrete adapter validates the prepared `AuthScheme` at its
  wire boundary and rejects a mismatched scheme with a typed configuration
  error before attaching the secret, instead of attaching it unconditionally.
- `opi-agent`: `InMemoryEvidenceSink` fails closed with the typed evidence
  error when `emit`/`finalize_artifact` run before `setup`, matching the file
  adapter's lifecycle contract.
- `opi-agent`: the closed decision enums `AuthorizationDecision` and
  `TerminalOutcome` are no longer `#[non_exhaustive]`.
- `opi-coding-agent`: the speculative `register_extension_tools` seam and the
  discarded `_extension_tools` parameter of `register_product_tools` were
  removed (extension tools remain excluded from product registration).
- `opi-coding-agent`: `NonInteractiveRunner::cancel` was replaced by
  `cancel_token(&mut self)`, which arms the next run generation and returns its
  clonable cancellation token before `run*` takes the mutable borrow.
- `opi-coding-agent`: conflicting registered project-trust resolver votes now
  combine fail-closed: `Deny` dominates `Trust` regardless of registration
  order, while `Trust` applies only when no resolver denies. This changes the
  previous first-decided short-circuit behavior for embedders.
- `opi-implement`: live implementation ledgers now require schema v2 and no
  longer auto-migrate a schema-v1 ledger. Historical v1 snapshots remain
  immutable audit evidence; preserve any still-live v1 file, then initialize
  and review a fresh v2 graph from the registered sources before resuming
  implementation.
- Project assurance: a Phase audit set is now a live index of independently
  installed `audit.<reviewer-id>.<model-id>.*` report groups rather than one
  atomically published generation. `audit.index.json` moves to schema 2 and
  member metadata to schema 3: there is no generation identity or set-wide
  head, each member carries its own committed `audit_head`, reports install
  immediately via `assurance_set.py complete`, and a reviewer/model re-run
  replaces its own entry while archiving the superseded run under
  `history/<audit-run-id>/`. Remediation consumes every indexed finding and
  binds approval to the exact `audit.index.json` digest alone. Legacy schema-1
  sets require the one-time `assurance_set.py migrate` and are not dual-read;
  assurance paths are now pinned to LF in `.gitattributes` so byte digests
  survive fresh checkouts.

### Added

- `opi-ai`: `ProviderCollection` with per-call `prepare_call` route/auth
  preparation, `AuthResolver`/`ResolvedAuth` carrying non-secret provenance,
  and typed collection failures (`RouteNotDispatchable`,
  `RequestRouteMismatch`, `CallCancelled`, `CredentialTerminated`,
  `AttemptAlreadyActive`, ...).
- `opi-agent`: the product-neutral evidence module — `EvidenceSink` lifecycle,
  `EvidenceRecorder`, `EvidenceRecord` with call-graph correlation,
  `EvidenceHealth`, and no-op/in-memory adapters; trusted tool registration
  (`RegisteredTool`/`ToolRegistry`) with mandatory `ToolAuthorizer`
  authorization and validated opaque capability identities.
- `opi-coding-agent`: opt-in `--trace <PATH>` evidence capture in interactive,
  non-interactive text, JSON, and RPC modes. The path is a capture root; every
  run receives an immutable child directory containing `evidence.jsonl` and
  `manifest.json`. Also added eager
  multi-route dispatch with cross-provider switching without harness
  reconstruction; `FileEvidenceSink` with fail-closed setup.
  The Reference Product owns digest-addressed `EffectiveUserPolicy` snapshots,
  fixed CLI/SDK/RPC assembly identities, built-in capability identities, and
  active-session bindings; Agent Core supplies only product-neutral validated
  types and enforcement mechanisms.

### Changed

- Project skills now derive executable graphs only from reviewed, registered
  Phase delivery sources instead of legacy parent-spec roadmap sections; graph
  approval, local commit authorization, historical audit evidence, eval
  uncertainty, and remediation formatting have explicit fail-closed
  boundaries. The bilingual skill manual now includes lifecycle return loops,
  per-skill side effects, and artifact ownership, and every skill uses the
  standard `SKILL.md` entry name. A bare `opi-document` invocation now performs
  an implementation-backed audit of every maintained current-product README;
  targeted and version-bump scopes are explicit.
- The Reference Product runs one coherent runtime: interactive,
  non-interactive/print, JSON/NDJSON, and RPC entry points expose equivalent
  route, authority, cancellation, and evidence semantics over the same
  `CodingHarness` (CI selects the same hermetic Phase 17 acceptance on Linux,
  macOS, and Windows).
- Legacy serialize-only trace files remain opaque and byte-identical at their
  existing locations; new-schema evidence never overwrites, rewrites,
  upgrades, down-converts, or deletes them, and sessions are never rewritten
  by load, normalization, resume, or fork.
- `opi-agent` session writers now emit envelope-based version 2 files whose
  headers carry a required exact runtime-input binding; `SessionHeader`
  construction requires that binding. The Reference Product reads genuine
  version 1 sessions without modifying their source bytes, then resumes or
  forks only after uniquely normalizing their recorded route into a parented,
  exactly bound version 2 child. Corrupt, unsupported, missing, or ambiguous
  legacy inputs fail closed before execution; only version 2 sessions are
  mutable writers.
- `opi-ai`: Bedrock HTTP streaming now treats decoder residue at EOF as a
  typed stream failure rather than flushing a pending successful terminal
  event.
- Evidence manifests are bound to the current run's exact system prompt,
  trusted tool schemas, route, inference budget, active session branch, and
  terminal provider response. Setup, requested-session reopen, and durable
  finalization failures now remain visible instead of silently degrading.
- `opi-agent`: an `after_tool_call` replacement now changes only the emitted
  and persisted presentation result; tool evidence retains the original
  lower-boundary execution outcome instead of allowing a hook to rewrite what
  actually executed.
- The public event boundary (`AgentEvent::redacted_for_public`) scrubs
  recognized credential patterns (API-key, bearer, and JWT shapes) from user
  message content, tool-result content, and terminal tool results before they
  reach NDJSON/RPC output; ordinary conversation content continues to echo
  verbatim.
- An invalid configured startup model (for example a mistyped
  `--model provider:model` id) exits at CLI startup with a typed diagnostic
  instead of panicking during harness construction.
- Providers configured with broken non-secret configuration (for example an
  invalid proxy URL) that are skipped during eager extra-route construction
  now surface a redacted startup diagnostic naming the dropped provider,
  instead of degrading later model switches to unexplained unknown-model
  errors.
- The RPC `session_info` `tree_read_error` field is summary-redacted like its
  sibling fields, so raw session-file paths no longer cross the RPC boundary.
- Local `credential_process` execution is granted a ten-second budget
  (previously three): cold shell startup on a loaded Windows host alone can
  exceed three seconds, turning healthy credential helpers into spurious
  typed timeouts. Cancelling a credential process now terminates its whole
  process group with a portable kill invocation, so descendants no longer
  survive resolver cancellation on Linux.

## 0.8.0 - 2026-08-12

No runtime behavior changes. This release consolidates the Opi specification
and project documentation, refreshes alignment and research evidence, and
refines repository governance plus the documentation-contract checker.
Published crate APIs and the `opi` CLI are unchanged from 0.7.3.

### Changed

- `docs/opi-spec.md` and `docs/opi-spec.zh.md` were substantially rewritten to
  tighten durable product direction, architecture invariants, and admission
  gates; `docs/CONTEXT.md` domain language was refreshed to match.
- README (EN/ZH) and the six crate-level READMEs (EN/ZH): top-level technical
  direction and project guidance streamlined; version surfaces updated to 0.8.0.
- Completed phase design documents were archived under `docs/snapshots/` and
  stale `docs/superpowers/specs/` references pruned; in-source design references
  in `opi-coding-agent` execution tests were repointed to their snapshot
  locations.

### Added

- Repository skill/workflow governance: admission and fidelity contracts across
  the `opi-audit`, `opi-eval`, and `opi-implement` skills.
- `scripts/opi-doc-check.py` was extended with new source-derived contracts,
  accompanied by a `scripts/test_opi_doc_check.py` test suite.
- Fresh pi 0.84.1 realignment reports (`docs/realign/2026-08-11-opi-vs-pi.*`,
  EN/ZH) and refreshed outward research evidence under `docs/research/`.

## 0.7.3 - 2026-08-11

> Note: on macOS, `opi-sandbox`'s seatbelt substrate does not propagate the
> invocation `TMPDIR` to the sandboxed target in this release, so sandboxed
> commands whose temp writes rely on `$TMPDIR` (for example `mktemp`) are
> denied on macOS. Linux is unaffected. Tracked for a follow-up.

### Breaking Changes

- `opi-coding-agent` 0.x API: `BashResult` now carries the required typed
  `BashOperationContext` and `BashExecutionContract` instead of duplicating
  exit, signal, truncation, and effective-contract state through flat fields
  and a magic diagnostic payload.
- `opi-coding-agent` 0.x: the built-in Phase 15 native sandbox is removed from
  the Opi core (migration 16.16.1). The `[sandbox]` section and the `--sandbox` /
  `--sandbox-require` flags are rejected in core without compatibility aliases;
  native restriction and its helper/capability-selection code now live in the
  standalone `opi-sandbox` package, selected through the `command.execute`
  execution backend instead of `[sandbox] mode`. Project-local
  executable/process package contributions are rejected; install globally,
  review, and enable.
- The workspace adds the `opi-protocol` and `opi-sandbox` crates (lockstep
  workspace version). `opi-protocol` owns only the versioned
  `command-execution-jsonl-v1` execution protocol; `opi-sandbox` depends on
  `opi-protocol` plus standalone dependencies and publishes Linux/macOS
  archives only (no official Windows artifact).

### Added

- `opi-coding-agent`: the `command.execute` capability with a Minimal Runtime
  default. The model-callable `bash` tool runs directly through the built-in
  `local` backend unless `[execution] strategy = "fixed"|"rules"|"model"` and
  user permission policy (`deny`/`ask`/`allow`; project layers cannot set
  `[execution.permissions]`) select an installed external adapter. Installed,
  Trusted, Enabled, Selected, and Permitted are five independent lifecycle
  gates implemented by `opi package add/remove/list/doctor` and
  `PackageActivationStore`. Once an external adapter is selected, failure is
  fail-closed and never falls back to local execution.
- `opi-coding-agent`: 14 stable redacted `ExecutionFailure` codes (for example
  `package_not_installed`, `permission_required`, `protocol_violation`) with
  distinct actionable remediation, surfaced with consistent redaction across
  text, NDJSON, RPC, and interactive outputs; `package doctor` and `opi doctor`
  emit their own stable doctor-local codes (`doctor_package_exec_lifecycle` /
  `doctor_package_exec_drift`) for execution-package lifecycle and drift.
- `opi-protocol`: versioned `command.execute` protocol types, bounded codecs,
  JSON schemas, and shared fixtures under the `command-execution-jsonl-v1` wire
  identity.
- `opi-sandbox`: a standalone library SDK (`SandboxPolicy`, `SandboxRequest`,
  `SandboxRunner`, `SandboxEvent`/`SandboxResult`) and human CLI
  (`opi-sandbox run`, `opi-sandbox backend --stdio`, `opi-sandbox doctor
  --json`) for L0 process-tree supervision and Linux/macOS workspace-write
  restriction, reusable without Opi and with no Opi configuration, session, or
  package dependency.
- `opi-sandbox` native guarantees: Linux uses Landlock filesystem-mutation
  restriction plus a fixed seccomp danger blocklist (with `network = deny`
  new-socket/TCP restrictions); macOS uses `sandbox-exec` with host
  reads/execution allowed and writes confined to the workspace and invocation
  temporary roots; Windows Job Objects provide L0 supervision only, with no
  official `opi-sandbox` artifact.

### Changed

- `opi-coding-agent`: command execution now reports the selected backend's
  effective placement and guarantee (`local` reports `supervised`,
  `opi-sandbox` reports `restricted`) after setup succeeds; adapter identity
  alone never establishes a guarantee. L0 subprocess-tree supervision remains
  in core for both local and external adapter processes.

### Fixed

- `opi-coding-agent` / `opi-agent`: routed timeout completions retain the stable
  `execution_timed_out` diagnostic and remediation, while public tool events
  replace backend-authored diagnostic prose and redact exact invocation values
  from adapter-reported execution-contract text.
- `opi-coding-agent`: package trust and release verification now hash the exact
  `package.toml` bytes, so line-ending-only manifest drift invalidates the lock
  consistently across activation, resolution, packaging, and artifact audit.
- `opi-protocol` / `opi-sandbox`: completed-frame semantics and diagnostic
  framing bounds are validated before encoding; protocol writes are bounded by
  the invocation deadline; and owner-death/teardown paths retain one process
  owner through confirmed tree cleanup.
- `opi-sandbox`: standalone CLI and protocol-backend runs now stream complete
  stdout/stderr bytes through bounded backpressure while retaining bounded SDK
  terminal previews, so successful output beyond 1 MiB is neither dropped nor
  duplicated.
- `opi-coding-agent`: routed bash execution now shares the local recoverable
  preview/full-output policy, text and TUI modes preserve redacted tool failure
  diagnostics after provider recovery, and exact-cap CRLF protocol frames are
  accepted.
- `opi-coding-agent`: protocol teardown now gives unconfirmed tree termination,
  child reap, or stderr drain precedence over the original failure; macOS
  production builds also receive their required `tempfile` dependency.
- `opi-sandbox`: added fail-closed macOS missing/unusable-helper coverage and an
  isolated Linux Landlock network test seam, and updated Linux policy decoding
  for the declared toolchain's lint gate.

### Non-Goals (Phase 16)

- No Docker/VM/SSH/Gondolin or remote adapters; no routing of file,
  navigation, or other built-in tools; no core-tool shadowing by extensions;
  no universal extension protocol or migration of `opi-extension-jsonl-v1`,
  RPC, NDJSON, or trace envelopes; no dynamic native-library loading; no
  composing multiple adapters for one invocation; no host-read or
  environment-variable confidentiality; no sandboxing of the extension process;
  no publisher authentication; no project-local executable contributions; no
  Windows AppContainer or restricted-token restriction; and no preserving of
  unreleased Phase 15 sandbox configuration aliases.

## 0.7.2 - 2026-07-31

### Breaking Changes

- `opi-tui` 0.x API: `AppState` gains the `AwaitingTrust(AwaitingTrustState)` variant for the Phase 15 interactive project-trust prompt. The enum remains exhaustive, so downstream exhaustive matches on `AppState` must add the arm. Because `AwaitingTrustState` owns a oneshot sender, `AppState` no longer implements `Copy`, `Clone`, `PartialEq`, or `Eq`; use the copyable `AppStatus` projection when only display state is needed.
- `opi-coding-agent` 0.x API: sandbox diagnostic constructors now accept the closed `SandboxReason` enum instead of arbitrary string-like reasons, and `LocalFileOperations::new` now requires a workspace-root path (the zero-sized `Default` implementation was removed) so workspace operations can remain capability-relative.

### Added

- `opi-coding-agent`: OS-native subprocess-tree sandbox for `bash` as opt-in defense-in-depth (explicitly not a security boundary). An always-on L0 baseline (`process_group(0)` on Unix, a kill-on-close Job Object on Windows) ships in every mode; `[sandbox] mode = "strict"` (default `off`) opts into L1/L2/L3 layers and `require` (default `false`) selects fail-closed vs the default fail-open-with-diagnostic policy. Linux strict L2 is a narrowed seccomp new-socket creation gate (denies `socket(AF_INET/AF_INET6/AF_NETLINK)`, preserves `AF_UNIX`) plus Landlock ABI 4 (Linux 6.7+) TCP bind/connect; on ABI 1-3 fail-open retains the socket gate and reports the missing TCP capability, while `require = true` fails before spawn. It has a fixed L3 danger blocklist and explicit inherited-fd/non-TCP/`io_uring` residuals (no claim of complete network isolation); macOS probes and launches `/usr/bin/sandbox-exec`; Windows is L0-only and `strict` degrades to L0. CLI: `--sandbox off|strict`, `--sandbox-require`; additive `opi.sandbox.degraded` and `opi.sandbox.unavailable` diagnostics carry a redacted `{ layer, reason }` payload.
- `opi-coding-agent`: per-tool `Operations` seam — `FileOperations` and `BashOperations` traits with `Arc<dyn>` constructor injection into `read`/`write`/`edit`/`bash`, layered below `PathPolicy` (which stays the pre-flight). The sandbox lives inside local `LocalBashOperations::exec`; the shipped `LocalFileOperations` performs workspace reads, metadata, directory creation, staging, and rename relative to a held workspace-root capability, while explicitly allowed external reads remain ambient. Nav tools (`grep`/`find`/`ls`/`glob`) take no Operations handle. The seam ships local impls only (no SSH/container remote backends). The production-path `sandbox.rs`, `tool/operations.rs`, and `sandbox/windows.rs` modules retain `#![forbid(unsafe_code)]`.
- `opi-coding-agent`: project-trust gate that gates *loading* (not tool execution) of project-local resources. `ProjectTrustStore` is a flat `Map<canonical_path, bool>` at `{user_config_dir}/trust.json` (`%APPDATA%\opi\trust.json` / `~/.config/opi/trust.json`), consulted once at startup before `discover_resources`. An untrusted project skips its `.opi/config.toml`, `.opi/{skills,fragments,themes,extensions}`, project-scope `.opi/packages.toml` adapter declarations (so native adapter children never start), and project `AGENTS.md`/`CLAUDE.md` system-prompt injection (a deliberate pi divergence; the files remain `read`-able). CLI: `--trust` / `--no-trust`; `[defaults] default_project_trust = "ask"|"always"|"never"` (default `ask`, global-only). Trust resolvers register through an explicit embedder-only `ProjectTrustResolverRegistry`; the standard CLI ships an empty registry, has no CLI `-e`, no native resolver loading, no built-in `/trust`, and no live mid-session trust mutation or project-resource reload.
- `opi-tui`: `AppState::AwaitingTrust` variant and trust prompt widget for the interactive project-trust ask (Trust / Trust-parent / Trust-session / Deny / Deny-session).

### Changed

- `opi-coding-agent`: configuration resolution stages user, project, explicit, environment, and CLI layers so project config stays unread until trust authorization, canonical precedence is preserved, and custom providers validate only after the final merge. `doctor` and `--list-models` now use the same headless trust preflight while explicit `--config` remains user-authorized.

### Fixed

- `opi-coding-agent`: hardened workspace file operations against ancestor symlink/junction swaps after path-policy checks, made atomic staging and bash capture spills cancellation-safe through RAII cleanup, and added rejected-path zero-backend-call coverage for Write/Edit.
- `opi-coding-agent`: retained Linux's independent seccomp socket gate below Landlock ABI 4, restricted seccomp engagement to verified x86_64/aarch64 targets, bound macOS launch to the probed absolute helper, and made sandbox diagnostic reasons closed and redaction-safe.
- `opi-coding-agent` / `opi-tui`: omit Trust-parent at filesystem roots and reject forged root-level selections instead of returning an unpersisted trusted decision.

## 0.7.1 - 2026-07-24

### Breaking Changes

- Raised the workspace Minimum Supported Rust Version (MSRV) from 1.85 to 1.97 (`rust-version` in `[workspace.package]`, inherited by all crates). Builds now require Rust 1.97 or newer; the workspace remains on edition 2024.
- `opi-ai` 0.x API: `Request` adds `timeout`, `extra_headers`, `cache_retention`, and `session_id`; `Provider` adds the object-safe `refresh_models` and `replace_model_catalog` methods; `ModelInfo` replaces flattened capability fields with one nested `ModelCapabilities` and adds exact `WireApi`, thinking-map, wire-compatibility, and pricing metadata; `Usage.cache_write_1h_tokens` and `Usage.reasoning_tokens` are corrected from `u32` to `Option<u64>` so absent and explicit zero remain distinct; and `CostBreakdown` removes the separate `cache_write_1h_cost` field. Downstream struct literals and custom provider implementations must be updated.
- The development OAuth provider ids `copilot` and `codex` are replaced by canonical `github-copilot` and `openai-codex`. There is intentionally no config alias or keychain credential migration; affected users must log in again with the canonical id.
- `opi-agent` 0.x API: `AgentError` gains an `AccountIdMissing { provider_id }` variant for provider credentials that are present but lack a required account id (e.g. an OpenAI Codex token without `chatgpt_account_id`). The enum is exhaustive, so downstream exhaustive matches on `AgentError` must add the arm. JSON, RPC, and text modes surface it as a typed `/login <provider>` remediation with an AuthFailure exit code, distinct from `CredentialRevoked`.

### Added

- `opi-ai`: IO-free, object-safe `CredentialStore`, `Credential`, `CredentialSource`, `OAuthProvider`, `OAuthCredential`, `LoginPresenter`, `AuthResolver`, and `ResolvedAuth` contracts; secret-free `AuthDescriptor::StoreCredential`; and typed non-retryable `CredentialNeeded` / `CredentialRevoked` provider failures.
- `opi-coding-agent`: OS-keychain credential persistence using Windows Credential Manager, macOS Keychain Services, or Freedesktop Secret Service across the six release targets, with env API-key fallback, cross-process mutation locking, redacted doctor/model-list probes, and explicit interactive `/login <provider>` / `/logout <provider>` flows for Anthropic Browser PKCE, GitHub Copilot Device Code, and OpenAI Codex Browser (default) or Device Code. Device-code flows present the public device code and never request manual paste-back. Non-interactive, JSON, and RPC modes report provider-specific `/login` remediation without constructing a presenter or starting OAuth.
- `opi-ai` / `opi-agent` / `opi-coding-agent`: request timeout and extra-header wire handling; production `session_id` propagation with provider-specific cache-affinity mappings; nested cache capabilities and Anthropic cache markers; and cache-write/reasoning usage accounting without double counting.
- `opi-ai`: deterministic atomic dynamic-model catalog replacement through `Provider::refresh_models` and `ProviderCollection::refresh`. This remains substrate-only with no production trigger.
- `opi-ai` / `opi-coding-agent`: public `ApiMappedProvider` and `[providers.custom.<id>]` multi-wire configuration, exact `WireApi` routing, model/provider API and base-URL precedence, wire-tagged compatibility metadata, thinking maps, model pricing tiers, shared lazy credentials, and reserved managed-header validation.
- `opi-coding-agent`: audited static pi-0.80.6 GitHub Copilot catalog mapped across Anthropic Messages, OpenAI Completions/Chat, and OpenAI Responses, plus the dedicated `openai-codex-responses` provider and audited OpenAI Codex catalog.

### Changed

- Concrete Anthropic, all three GitHub Copilot routes, and dedicated OpenAI Codex Responses re-resolve authentication inside every returned stream. TUI `/help` discovers `/login` and `/logout` through the production dispatcher; after a pre-output `CredentialNeeded`, only a successful explicit login for the same provider retries the same pending turn, exactly once and without a duplicate user message. Missing or revoked credentials never auto-login.
- `CostBreakdown` remains separate and `Copy` with four public lines (`input_cost`, `output_cost`, `cache_read_cost`, and `cache_write_cost`): the weighted one-hour cache-write subset is folded into `cache_write_cost`, reasoning stays inside `output_cost`, and neither subset is counted twice.

### Fixed

- `opi-ai`: enforce selected-model capability preflight on every public dispatch path, collect complete atomic refresh batches, apply Anthropic compatibility metadata, preserve initial Chat tool arguments, materialize mapped-provider catalog overrides, and calculate cumulative cost from exact `u64` totals.
- `opi-coding-agent`: reject ambiguous provider identities, preserve foreign process-default keyring ownership, strictly decode credential envelopes, serialize OAuth refresh against public writes, and exercise the production TUI event dispatcher in debug and release test profiles.
- `opi-coding-agent`: the `ls` and `find` tools and the `write`/`edit` details now relativize inside-workspace paths to match `read`, so absolute workspace roots no longer leak into model-visible tool output or NDJSON `details` (macOS `/var`→`/private/var` symlink previously defeated the relativization). Also fixes the macOS and Freedesktop keychain backends failing to compile on Unix (the `apple-native-keyring-store` `keychain` and `zbus-secret-service-keyring-store` `rt-tokio-crypto-rust` features were not enabled), which had left the Phase 14 credential stores unbuildable on Linux/macOS.

## 0.7.0 - 2026-07-09

### Added

- `opi-coding-agent`: `--json-compact` opt-in flag that makes streamed `text_delta` updates constant-size (~linear byte cost for long streamed turns). It omits the redundant `assistant_event.partial` snapshot and empties the cumulative text in `event.message` for those updates. Default `--json` output and `NDJSON_SCHEMA_VERSION = 2` are unchanged.
- Repository: `scripts/opi-artifact-audit.py` (plus `.ps1`/`.sh` wrappers) — a deterministic, network-free checker for saved runtime, NDJSON, session, provider, and browser evidence (workspace-root leakage, all-zero timestamps, provider-turn mismatch, duplicate `text_delta` partials, failure claims without preserved artifacts) — paired with an `opi-implement` Artifact Truthfulness Gate (Phase D.0a) requiring verified artifacts for runtime/CLI/NDJSON/session claims. Backed by a fixture-driven `opi-coding-agent` integration test.

### Changed

- `opi-coding-agent`: `session_summary` now includes `provider_turns` (provider request/response cycles, i.e. `TurnStart` events) alongside the existing `turns` (user prompt turns), so a tool-using prompt usually reports `provider_turns > turns`.
- `opi-release`: pre-flight checks are documented as deterministic and must not depend on live provider or dogfood runs; any cited dogfood evidence must already have passed the `opi-implement` Artifact Truthfulness Gate.
- Bumped the workspace version to `0.7.0` and refreshed the Phase 4 and Phase 6 specification-hash ledgers to match the current `docs/opi-spec.md`.
- This release publishes the publishable crates to both GitHub Releases and crates.io in dependency order.

### Fixed

- `opi-ai` / `opi-coding-agent`: support custom OpenAI-compatible chat completions endpoint paths for providers whose `base_url` already includes a provider-specific API prefix (e.g. BigModel `/api/paas/v4/...`), configured via `chat_completions_path` on an `openai_compatible` profile. Default OpenAI/OpenRouter/Mistral behavior still posts to `/v1/chat/completions`.
- `opi-ai` / `opi-agent` / `opi-coding-agent`: populate runtime message timestamps instead of emitting `timestamp_ms: 0` for runtime-produced user, assistant, and tool result messages.
- `opi-coding-agent`: avoid exposing resolved absolute workspace paths in successful `read` tool output text and structured `details` for inside-workspace reads.

## 0.6.5 - 2026-07-06

### Added

- `opi-agent`: Phase 13 session entry model. The session journal gains typed, forward-compatible entries (`session_info`, `model_change`, `thinking_level_change`, `label`, `branch_summary`) layered additively on the v1 header, with no automatic migration. `SessionReader` now distinguishes unknown future entry types (reported via `CrashRecovery::unknown_count`) from genuine corruption, and treats a JSON object lacking a `type` field as corrupt. `CrashRecovery` is now a struct `{truncated_line, corrupt_count, unknown_count}`. `SessionFacade` gains `enqueue_*` metadata methods that parent entries to the active content tip without advancing it.
- `opi-agent`: reusable session context reconstruction. `reconstruct_context(&[SessionEntry], &CrashRecovery) -> ReconstructedContext` deterministically walks the active branch by `parent_id`, applies compaction and `branch_summary` entries at their documented positions, collects model/thinking/session_name/labels/extension_state metadata parented to the active chain, and emits diagnostics for missing parents plus forwarded corrupt/truncated/unknown observations.
- `opi-coding-agent`: interactive session metadata commands. `/name`, `/label`, `/unlabel`, and `/session info` (plus RPC `session_info`) append and read typed `session_info`/`label` entries through `SessionCoordinator` parented to the active content tip without advancing it; labels and `session_info` never enter provider context.
- `opi-coding-agent`: local session export. `opi --export-session <id-or-path> --format markdown|json [--output ...]` supports active-branch and full-tree scopes, include/exclude flags for tool output and thinking content, and a Phase 7 redaction mode (`summary|verbose|none`). Dispatch runs before config/provider construction (network-free); the source session is opened read-only and stays byte-for-byte identical on success and failure.
- `opi-coding-agent`: session/tree handoff metadata. RPC `session_info` now emits active-branch `entry_count` and a redacted `branch_summary`, plus a `branches[]` array of `{tip, summary, entry_count, depth, active}` built from `SessionTree`, so embedders can render branch/session pickers without re-parsing JSONL. `session_picker_items` prefixes the typed session name to the display line and appends the label set to metadata.
- `opi-agent` / `opi-coding-agent`: resume and fork re-apply recorded model and thinking metadata when provider-compatible (`ResumeInfo` carries `recorded_model`/`recorded_thinking`), and `--list-sessions --json` emits deterministic rows carrying name, labels, active branch, model, and thinking metadata reconstructed from the active branch.

### Changed

- `opi-coding-agent`: resume, fork, branch-select, non-interactive resume, and `--list-sessions` now route through `opi_agent::session_context::reconstruct_context` instead of a duplicated product-only JSONL walker, which is retired.
- Documented the session format/version policy (v1 header kept, additive entries, no automatic migration), the unknown-future-entry vs corrupt recovery split, and local export/redaction/sensitivity behavior in `docs/opi-spec.md` and the crate READMEs (EN + ZH), with Phase 13 non-goal guard tests pinning the boundaries.
- Bumped the workspace version to `0.6.5` and refreshed the Phase 4 specification-hash ledger to match the current `docs/opi-spec.md`.
- This release publishes the publishable crates to both GitHub Releases and crates.io in dependency order.

### Fixed

- `opi-agent` / `opi-coding-agent`: aligned active-branch reconstruction across resume, fork, export, and session metadata, including invalid leaf fallback, rootless pre-turn metadata, and legacy no-leaf multi-root sessions.
- `opi-agent` / `opi-coding-agent`: surfaced stale `Leaf` fallback diagnostics, preserved metadata parented through active metadata entries during fork/resume seeding, shared harness session-tree reads across branch/RPC paths, and kept verbose session exports from redacting non-secret path evidence.
- `opi-coding-agent`: persisted model and thinking changes before mutating runtime state, forwarded stored branch summaries to providers on resume, redacted branch summaries and custom export messages, and kept RPC/session diagnostics from duplicating or hiding recovery errors.
- `opi-coding-agent`: handled empty `/name`, `/label`, and `/unlabel` commands locally instead of forwarding them to the model; `--format md` is now accepted as a documented export alias.

## 0.6.4 - 2026-07-05

### Added

- `opi-ai`: provider error taxonomy. `ProviderError::category()` returns one of nine documented `ProviderErrorCategory` classes (`Auth`, `Config`, `Request`, `Network`, `RateLimit`, `Provider`, `Stream`, `Capability`, `Cancelled`), distinguishing local pre-request failures from provider 4xx/5xx responses. Provider-side error diagnostics are redacted before reaching public surfaces.
- `opi-ai`: OpenAI-compatible provider profiles accept a `CompatConfig` (per-model `ModelCompatOverride` for role and max-tokens overrides, plus custom `extra_headers`) so Azure/OpenRouter/Mistral-style profiles can carry documented compatibility flags.

### Changed

- `opi-ai`: OpenAI-compatible streaming usage now requests `stream_options.include_usage` when `usage_in_stream` is enabled, preserves usage updates from any streaming chunk, and records OpenAI Chat response IDs from any chunk carrying `id`, not only role chunks.
- `opi-agent`: retry diagnostics now distinguish exhausted retry budgets from retry suppression after partial provider output.
- `opi-ai` / `opi-coding-agent`: missing usage is tracked explicitly as unknown instead of known-zero usage; session cost summaries are omitted when any turn has unknown usage or when pricing is unknown.
- Bumped the workspace version to `0.6.4` and refreshed the Phase 4 and Phase 6 specification-hash ledgers to match the current `docs/opi-spec.md`.
- This release publishes the publishable crates to both GitHub Releases and crates.io in dependency order.

### Fixed

- `opi-ai`: OpenAI Responses tool-call deltas and item completion now route by output item identity instead of the last observed tool call.
- `opi-ai`: OpenAI Responses text lifecycle events now report the actual content index when text follows a tool call.
- `opi-ai`: Bedrock HTTP streaming now flushes a pending terminal `Done` event when metadata is absent.
- `opi-agent`: provider-returned cancellations now surface as `AgentError::Cancelled`.
- `opi-agent`: compaction and session-persistence public events redact secret-looking error text.

## 0.6.3 - 2026-07-01

### Added

- `opi-agent`: the agent loop lifts each tool-owned `ToolDiagnostic` into a Phase 7 `Diagnostic` (per-cause `CODE_TOOL_*` code + structured context) and mirrors it as a diagnostic-linked trace record, instead of collapsing every tool failure to a generic `tool_execution_failed` carrying only the tool name. `bash` failure diagnostics (nonzero exit, timeout, cancellation) now carry operation context (exit_code/cancelled/timed_out/truncated; raw command omitted).
- `opi-agent`: `AgentEvent::ToolExecutionEnd` exposes a `diagnostics` array on the JSON/NDJSON and RPC output paths (additive, `skip_serializing_if` empty; old payloads round-trip via `#[serde(default)]`). The provider-facing `ToolResultMessage` is unchanged.

### Changed

- Clarified Phase 11 tool-result, event, and session metadata contracts in the normative specs, including public redaction boundaries for tool details and diagnostics.
- `opi-coding-agent`: exhausting `max_turns` with tools still pending now returns `AgentError::MaxTurnsExceeded` and emits a `agent_max_turns_exceeded` warning diagnostic + trace, instead of silently returning `Ok(messages)`. Non-interactive/RPC runs that previously exited `0` on turn-cap exhaustion now exit `RuntimeFailure` (`1`). Runs that exhaust without pending tools (e.g. steering-driven continuation, zero-turn runs) still complete normally.
- Bumped the workspace version to `0.6.3` and refreshed the Phase 4 specification-hash ledger to match the current `docs/opi-spec.md`.
- This release publishes the publishable crates to both GitHub Releases and crates.io in dependency order.

### Fixed

- `opi-agent`: redacted command/path-sensitive tool metadata before public events and session persistence while preserving provider-facing tool result content.
- `opi-coding-agent`: hardened Phase 11 built-in tool behavior for read byte caps and line-ending metadata, write-to-directory diagnostics, bash process/temp reliability, and bounded navigation work with skipped-file diagnostics.
- `opi-coding-agent`: corrected CLI help and README descriptions for Phase 11 tool policy, `glob` framing, and unique-match edit behavior.
- `opi-ai`: provider wire-converters now preserve failed tool-result semantics instead of making failure indistinguishable from success. Anthropic emits native `is_error: true` on the `tool_result` content block; OpenAI Chat (incl. Azure/OpenRouter/Mistral via the shared adapter) and OpenAI Responses prefix a deterministic `[tool_error] ` marker to the tool-output string (neither API has a native error field, and Responses does not accept a client-set `status` on input items); Gemini (incl. Vertex) sets `error: true` inside the `functionResponse.response` Struct. Bedrock already used native `toolResult.status`. The `is_error: false` body is byte-identical to the pre-fix shape on every provider.
- `opi-agent`: the `MaxTurnsExceeded` classification (previously dead code) is now constructed and classified at runtime. Tool-failure diagnostics now surface the per-cause filesystem/error code from the 11.2 taxonomy rather than the single generic collapse.
- `opi-coding-agent`: marked the `#[cfg(unix)]` `getuid()` permission-skip-guard `extern "C"` blocks in the find/ls/read-write-edit-bash tests as `unsafe extern` so they compile under the edition-2024 enforcement of newer Rust stable.

## 0.6.2 - 2026-06-28

### Added

- `opi-ai`: provider collection and authentication seam — a dedicated collection/auth runtime that lets model/auth ownership move out of ad hoc provider construction.
- `opi-agent`: generic `AgentHarness` seam separating generic phase/snapshot/session orchestration from the product-specific coding harness.
- `opi-agent`: session repository/facade seam (`SessionFacade`, `SessionRepo`) giving richer session context a first-class entry point instead of CLI-only writes.

### Changed

- `opi-coding-agent`: provider construction centralized into `provider_factory`; when a configured HTTP proxy fails to build, provider construction and `--list-models` now surface `failed to build HTTP client with proxy config: <cause>` instead of the bare cause string (message-wording change only).
- `opi-coding-agent`: `CodingHarness` documented as a product wrapper over the generic `opi-agent` seams, with runtime hook boundaries documented (Phase 10 WS10.4).
- Added Phase 10 documentation guards and an exit-trace completeness gate, and refreshed the root and crate READMEs, `opi-spec`, and the pi alignment matrix for the post-Phase-10 current state.
- Bumped the workspace version to `0.6.2` and refreshed the Phase 4 specification-hash ledger to match the current `docs/opi-spec.md`.
- This release publishes the publishable crates to both GitHub Releases and crates.io in dependency order; it is the first crates.io release since `0.5.4` (`0.6.0` and `0.6.1` were GitHub-only documentation/guard-test releases).

### Fixed

- Addressed Phase 10 audit findings across the centralized provider factory and surrounding documentation.

## 0.6.1 - 2026-06-25

### Added

- `opi-coding-agent`: Phase 9 pi 0.80.2 baseline documentation guard tests pin the durable alignment-matrix evidence baseline, the normative specification, and the pi alignment matrix against `.repo/pi-0.80.2` as the current studied upstream, keep the Phase 9-14 roadmap consistent across English and Chinese counterparts, and reject current-scope overclaims for deferred ecosystem breadth (OAuth parity, image generation, custom extension UI parity, npm/gallery, web/share, and pi session compatibility).

### Changed

- Recorded the Phase 9.1 alignment-matrix, Phase 9.2 normative-specification, and Phase 9.3 supplemental-design baseline evidence, and archived the opi-implement Phase 9 ledger snapshot.
- Bumped the workspace version to `0.6.1` and refreshed the Phase 4 specification-hash ledger to match the current `docs/opi-spec.md`.
- This release is published to GitHub only; crates.io publishing is intentionally skipped because it contains documentation and guard-test changes only.

## 0.6.0 - 2026-06-24

### Changed

- Realigned the implementation roadmap against the `pi` 0.80.2 evidence baseline, adding Phase 9 baseline realignment, Phase 10 architecture deepening, and refreshed Phase 11-14 planning documents.
- Updated the English and Chinese technical specification and pi alignment matrix to reflect the current roadmap and phase boundaries.
- This release is published to GitHub only; crates.io publishing is intentionally skipped because it contains planning and documentation changes only.

## 0.5.x (0.5.0 - 0.5.4, 2026-06-07 to 2026-06-24)

Phase 4 and its hardening: the extension system (lifecycle hooks, custom
tools, commands, messages, state), RPC JSONL mode with SDK embedding types,
progressive resource discovery, session branching (`--fork`, `/tree`,
`/fork`, `/clone`), streaming proxy, custom provider registration,
OpenAI-compatible provider profiles, and package manifest V2 process
adapters bridged into the extension API with example packages.
Observability landed with a shared `Diagnostic` vocabulary and structured
redacted diagnostics across provider, retry, tool, compaction,
session-recovery, and RPC paths, the `ProviderErrorCategory` taxonomy, an
unstable trace envelope (`--trace`, RPC `trace` command, NDJSON
`StartupDiagnostics`), `opi doctor`, and machine-readable RPC `error_code`s.
SDK schema 3, NDJSON schema 2; `opi-web-ui` was removed from the workspace.

## 0.4.x (0.4.0, 2026-06-02)

Phase 3: cloud provider expansion (AWS Bedrock, Azure OpenAI, Google Vertex
AI), HTTP/HTTPS proxy support, image input across the stack, `find` and `ls`
tools, fuzzy pickers, terminal image rendering, shell completions, and
AGENTS.md/CLAUDE.md context loading.

## 0.3.x (0.3.0, 2026-05-25)

Phase 2 hardening: six LLM providers with retry/backoff and cost tracking,
session v1 JSONL persistence, context compaction, configurable TUI
(keybindings, themes, DiffView), and `--json` NDJSON output mode.

## 0.2.x (0.2.0, 2026-05-22)

Phase 1 MVP: Anthropic-based coding assistant with six tools, basic TUI,
TOML config precedence, and mock-provider integration tests.

## 0.1.x (0.1.0 - 0.1.1, 2026-05-20)

Initial scaffolding: five-crate workspace under lockstep versioning with
placeholder APIs, the `opi-release` and `opi-implement` skills, CI
workflows, and the technical specification document.
