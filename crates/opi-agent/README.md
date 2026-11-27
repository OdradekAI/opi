# opi-agent

[![Crates.io](https://img.shields.io/crates/v/opi-agent.svg)](https://crates.io/crates/opi-agent)
[![Docs.rs](https://docs.rs/opi-agent/badge.svg)](https://docs.rs/opi-agent)

> Provider-independent agent runtime used by [opi](https://github.com/OdradekAI/opi).

[Simplified Chinese](README.zh.md) | [opi workspace](../../README.md)

Provider-independent agent runtime for Rust: the agent loop, JSON-Schema tool
contract, lifecycle hooks, session storage and compaction, SDK/RPC types,
extensions, and a streaming proxy — the engine `opi-coding-agent` builds on.

```sh
cargo add opi-agent
```

## Status

Current crate version: `0.8.4`, inherited from the workspace package version.

`opi-agent` owns the agent loop and runtime primitives: tool contracts,
tool-argument normalization/validation through the opi-ai private schema
dialect, parallel/sequential tool execution, lifecycle
hooks, event emission, steering/follow-up queues, session JSONL storage,
branch reconstruction, context compaction, SDK/RPC types, extensions, local
diagnostics, redacted evidence records, and streaming proxy support.

The runtime contract stays focused on the loop itself rather than adding
workflows. Tool results carry `truncated` and tool-owned structured diagnostics,
which the loop lifts into the shared diagnostic/evidence system and exposes on
public `ToolExecutionEnd` events while keeping provider-facing tool-result
messages limited to LLM-visible content and failure state.
`ProviderErrorCategory` values from `opi-ai` map into redacted diagnostics and
evidence records, provider-returned cancellations surface as `AgentError::Cancelled`,
and retry diagnostics distinguish exhausted retry budgets from suppression
after partial provider output. Since the AIR-007 cutover, the loop owns no
acquisition scheduling of its own: `prepare_call_with_policy` freezes the
product retry count into the SDK `AcquisitionPolicy`, and the loop schedules
only the attempts the prepared call admits (`retry_admission`), waiting
cancellably on the SDK-computed delay while `AutoRetryStart`/`AutoRetryEnd`
events, retry diagnostics and Retry evidence records keep their shapes.
Append-only session storage writes version 2
headers with an exact runtime-input binding; legacy version 1 input remains
read-only. Metadata entries do not enter provider context, but branch summaries
do, through `session_context::reconstruct_context`.

It depends on `opi-ai` for provider and message types. It does not implement the
`opi` CLI, terminal UI, or built-in filesystem/shell tools; those live in
`opi-coding-agent` and `opi-tui`.

## Auth and Session-Affinity Boundary

`opi-agent` does not perform credential IO or construct OAuth providers. It
does preserve typed auth outcomes across the live loop: non-retryable
`ProviderError::CredentialNeeded`, `ProviderError::CredentialRevoked`, and
`ProviderError::AccountIdMissing { provider_id }` map to matching `AgentError`
variants and redacted diagnostics without string matching. Account-id absence
is non-retryable and distinct from revocation; product layers use the canonical
`/login <provider>` remediation. The outer interactive product may retry one pre-output pending turn exactly
once after a successful explicit login for the same provider; non-interactive
products never prompt, and revoked credentials never trigger automatic
re-login. `opi-agent` only preserves the typed outcomes and existing message
buffer; the coding-agent outer TUI owns login and retry policy.

The agent also carries an opaque `session_id` from `Agent` through
`AgentLoopContext` into every provider `Request`. It owns no persistence or
provider-specific header mapping: `opi-coding-agent` supplies the active
session id, and `opi-ai` adapters decide whether their reviewed cache-affinity
mapping consumes it.

## Core Abstractions

| Item | Purpose |
|------|---------|
| `Agent` | Stateful wrapper around the loop with prompt, continue, abort, subscribe, steering, follow-up, and atomic complete-state replacement. Trusted `RegisteredTool`s and a `ToolAuthorizer` are supplied at construction; public run operations return `AgentRunResult`. |
| `AgentRunResult` / `AgentLoopResult` | Must-use typed results that retain actual state/messages, the owning error (if any), terminal outcome, and evidence health instead of discarding lifecycle truth on failure. |
| `Tool` | JSON Schema based tool contract with cancellable execution and optional progress updates. |
| `RegisteredTool` / `ToolRegistry` / `ToolAuthorizer` | Immutable trusted tool registration and mandatory per-invocation authority boundary. |
| `ExecutionMode` | Controls whether a tool can run in a parallel batch or forces sequential execution. |
| `AgentHooks` | Lifecycle hooks for context transforms, LLM conversion, tool policy/results, stopping, and next-turn preparation. |
| `AgentEvent` | Runtime event stream for lifecycle, streaming text, tool calls, queues, retries, compaction, and end state. |
| `AgentSessionEvent` | Session-level event protocol used by `opi --json`. |
| `AgentLoopConfig` | Immutable provider retry configuration (the per-call acquisition policy source); no intrinsic turn budget. |

## Loop Shape

The loop emits a fixed runtime event order. `AgentStart` fires once before the
first turn and `AgentEnd` fires once on every termination path (normal stop,
hook stop, cancellation, or error). The loop has no intrinsic turn limit;
`PrepareNextTurnContext.turn` counts completed turns as `u64` and resets for each
invocation. A caller can enforce an explicit budget through the fallible hooks
and return `AgentError::MaxTurnsExceeded` before another provider dispatch:

```text
agent_start                              # once, before the first turn
  poll initial steering                   # delivered before the first request
  for each turn:
    cancel check                          # cancelled -> AgentEnd, AgentError::Cancelled
    turn_start
    append pending input                  # QueueUpdate; after any state replacement
    transform_context                     # AgentHooks::transform_context
    convert_to_llm                        # AgentHooks::convert_to_llm
    Models::prepare_call(Request)
      validate route/request model schema and capabilities
                                         # hook transformations have already run
      PreparedProviderCall::start_attempt
      message_start                       # assistant stream Start
      message_update                      # per text/thinking delta
      message_end                         # complete assistant message
      if tool calls are present:
        tool_execution_start              # per tool call
        resolve trusted registration
        before_tool_call                  # may block; never grants authority
        normalize + validate tool args (opi-ai private schema dialect)
        authorize tool call               # mandatory trusted ToolAuthorizer
        tool.execute                      # parallel batch, or sequential if any tool is Sequential
        after_tool_call                   # AgentHooks::after_tool_call (may replace result)
        tool_execution_end                # per tool call
        turn_end                          # assistant message + tool_results
      else:
        turn_end                          # assistant message, no tool_results
    should_stop_after_turn                # observes the completed state
                                         # true -> AgentEnd, success; no preparation/polling
    drain steering queue
    if no steering and no automatic tool continuation:
      pop follow-up queue                 # one message; empty -> stop
    prepare_next_turn                     # only a warranted next turn
    validate candidate as one unit
    apply candidate atomically
    if no pending input -> poll steering again
                                         # collect input queued during preparation
agent_end                                 # once, on termination
```

Boundaries:

- `transform_context` and `convert_to_llm` finish before
  `Models::prepare_call` validates the resulting request against
  the resolved model schema, wire, and capabilities.
- `should_stop_after_turn` observes the completed state after `turn_end` and
  before queue polling or preparation. A terminal stop skips both.
- `prepare_next_turn` builds a complete candidate away from live state only
  when another provider turn is warranted. Validation and application are
  atomic; errors and cancellation retain prior state and undelivered input.
  Returning `Some` cannot itself cause continuation.
- Steering precedes follow-up. Follow-up is popped only when no automatic tool
  continuation or steering remains. Pending input is appended after preparation;
  steering is polled again after preparation only if no input was already selected.
- `CompactionEngine` is a context-size primitive; the coordinator connecting it
  to persisted CLI sessions lives in `opi-coding-agent`.

Retryable provider errors such as rate limits and timeouts can be retried
through `AgentLoopConfig.retry`: its `max_attempts` becomes the per-call
policy frozen into the SDK acquisition owner, and the delays are
SDK-computed from the source family table. Retry start/end events are
surfaced through `AgentEvent`.

## Hook Semantics

An `AgentHooks` implementation must provide `convert_to_llm`. The other
methods have defaults. The table follows a turn through message conversion,
tool execution, the stop decision and preparation for another turn.

| Hook | Order / effect |
|------|----------------|
| `transform_context` | Runs before provider conversion; may alter app-level messages. |
| `convert_to_llm` | Converts app messages to provider messages and filters session-only state. |
| `before_tool_call` | Runs after trusted tool resolution and before JSON Schema argument validation and mandatory authorization; may `Deny` to block execution (the deny reason becomes the tool error). `Continue` is not an authorization grant. |
| `after_tool_call` | Runs after execution and before the final `ToolExecutionEnd` event; may `Replace` the presentation result so the replacement is emitted and persisted, while tool evidence retains the original lower-boundary execution outcome. |
| `should_stop_after_turn` | Observes the completed turn before queue polling and preparation; `true` ends the run immediately. |
| `prepare_next_turn` | Runs only for warranted continuation after the stop decision and input selection; returns an optional complete candidate validated and applied before the next provider dispatch. |

Persistent context changes use `prepare_initial_turn` or
`prepare_next_turn_transaction`, followed by intrinsic and product
`validate_prepared_state` checks, then `commit_prepared_state`. A transition
has one external commit owner, declared by `owns_preparation_commit`.
Cancellation may interrupt preparation; once commit starts, Core awaits its
acknowledgement and installs a committed candidate before handling cancellation
or later failure. `PreparationEvidence` records compaction and real summary
calls under the same run without consuming a task turn. `prepare_context_armed`
uses this transition without dispatching a task request. Extension wrappers
forward these methods and retain the normal preparation ordering.

Extension composition: `ExtensionRegistry::wrap_hooks` runs the base
`AgentHooks` method first, then each extension in registration order. A
`Block` from an extension's `on_before_tool_call` stops the chain at the first
block; later extensions are not consulted. Extension `on_after_tool_call`
observers cannot modify the result; only the base hook can `Replace`.

## Tool Scheduling

The scheduler batches the tool calls carried by one assistant message and runs
each batch by these rules:

- The global default execution mode is `Parallel`. A tool overrides it by
  implementing `Tool::execution_mode` to return `Sequential`.
- If any tool call in a batch reports `Sequential`, the entire batch runs
  sequentially; otherwise the batch runs in parallel.
- In a sequential batch, tool calls run strictly in assistant source order:
  each call starts, executes, and finishes before the next begins.
- In a parallel batch, every `ToolExecutionStart` is emitted before any result
  is awaited, and results are gathered with `join_all`, which preserves source
  order. `ToolExecutionEnd` events are therefore emitted in source order in the
  current runtime; the contract permits completion-order emission, so observers
  must not depend on a specific end-event ordering across parallel tools.
- Persisted `ToolResult` messages follow assistant source order in both
  sequential and parallel batches, independent of completion order.
- When every finalized result sets `terminate`, the batch suppresses automatic
  tool continuation. The stop hook still runs, and queued messages can continue
  the run. A single non-terminating result preserves automatic continuation.

An assistant response ending with `length` cannot launch any of its tool calls,
even when their arguments are valid JSON. The loop emits an error result for
every call in source order without invoking tool hooks, authorization, or
execution. These non-terminating failures preserve normal stop and continuation
handling; a length response without tool calls does not create another turn.

For a resolved tool, `before_tool_call` runs first (it observes the raw
proposed arguments); argument validation then runs before mandatory
authorization and `Tool::execute`. Validation normalizes a clone of the final
parsed arguments through the opi-ai private schema dialect (optional-null
deletion, the pinned Pi coercion corpus) and checks the normalized root
against the registration's original schema; the exact validated value is the
value authorized and executed (AUT-002). The compile+validate stage runs on
the blocking pool under the registration's generation-owned compiled schema
(a replaced registry yields new compilations; in-flight calls keep theirs),
and cancellation discards the result without claiming a synchronous hard-kill
of the engine. A validation failure is a normal runtime outcome, not a loop
error: an error `ToolResult` (`is_error = true`, `terminate = false`) with
redacted failures (instance pointer, keyword, schema-derived reason only) is
persisted and the run continues. The hook has already run, but the authorizer
and tool do not. An unknown tool is rejected before the hook. The loop builds
each provider request through the SDK's canonical transcript seam
(`opi_ai::transcript::normalize_context`), folding the convenience system
prompt and the trusted registry's tool definitions into one leading system
message (AIR-020); adapters consume only that normalized input.

Invalid initial or stored tool declarations fail before provider dispatch. The
registry freezes schema validation at installation; only trusted non-execution
branches write typed `not_executed` facts, and actual tool effects never do.

## Tool Results and Diagnostics

`ToolResult` is the runtime result contract shared by built-in tools, custom
tools, and extension tools:

| Field | Meaning |
|---|---|
| `content` | LLM-visible text or image output. |
| `details` | Optional structured metadata for runtime, UI, JSON/RPC, and evidence boundaries. |
| `is_error` | Whether the result represents a tool failure. |
| `terminate` | Suppresses automatic tool continuation when every batch result sets it; queued input may still continue. |
| `truncated` | Whether output was shortened or bounded. |
| `diagnostics` | Tool-owned structured cause records (`code`, `message`, `context`). |

The agent loop reads diagnostics after `after_tool_call`, so replacement results
can replace diagnostic context too. Each `ToolDiagnostic` is lifted into a
shared `Diagnostic` and diagnostic-linked evidence record. Public events are
redacted before emission; provider requests receive only the tool result
content, `is_error`, `truncated`, and timestamp fields through
`opi_ai::message::ToolResultMessage`.

## Cancellation

Cancellation has one observable contract across every path — provider stream,
tool, adapter best-effort cancel, RPC abort, interactive abort, and shutdown.
The mechanisms differ, but the outcome is the same: cancelled work emits a
terminal event or diagnostic, no run is left pending, and session storage
records only finalized state.

In `agent_loop` a single `CancellationToken` is checked at three points each
turn — before the turn starts, during provider streaming, and during retry
backoff. When cancellation is observed the loop records an informational
`agent cancelled` diagnostic (tagged with the lifecycle phase), emits the
terminal `AgentEnd` event carrying the finalized message buffer, and returns
an `AgentLoopResult` whose error is `Some(AgentError::Cancelled)`. Partial
streaming content accumulated for an
in-flight assistant message is discarded: it is only pushed to the message
buffer when the stream's `Done` event arrives, so a cancel mid-stream writes
no partial assistant message.

Turn attempts and preparation summary calls use independently started AI
executions. Dropping an agent operation's future stops its waiting and event
processing; the started model call continues. It does not finish the agent run
or commit a later response to agent state. To cancel, trigger the run's token
and keep awaiting the operation. The agent explicitly aborts and joins its AI
execution before returning cancellation, including when an outer preparation
hook is interrupted and the source ignores the token. This confirms release of
the execution's source, not completion of a provider's separately spawned tasks
or session resources; those still use `Models::cleanup_session_resources`.
Cancellation retains priority over already buffered model events.

Consumers must tolerate open turns on early provider exits. Provider failure
and provider-stream cancellation may emit `TurnStarted` without a matching
`TurnEnded`; the terminal boundary for those paths is `AgentEnd` plus the
linked diagnostic.

`Agent::abort` cancels the active run's token; the token is reset before the
next operation, so a cancelled runtime returns to idle and accepts a new
prompt. Callers that await product preflight may use the public but doc-hidden
`Agent::arm_run`/`ArmedAgentRun` and matching `*_armed` operation: the opaque
value binds cancellation to exactly one Agent and its latest generation, and a
foreign or stale value produces typed `AgentError::InvalidArmedRun`. A tool that observes its
`CancellationToken` returns promptly — the process adapter tool returns
`ToolError::Cancelled` after a best-effort `cancel` message is dispatched to
the adapter child — and the result becomes a finalized error tool result, not
a hang. RPC abort, interactive abort, and shutdown all reduce to this same
token primitive, so the observable contract is uniform across embedder
boundaries.

Session persistence is append-only per finalized `AgentMessage::Llm` entry, and
a turn whose typed run result carries `AgentError::Cancelled` is not persisted at all,
so storage can never contain a partial assistant message or a half-applied
tool result.

Public `Agent` run operations return a must-use `AgentRunResult`, while the
low-level `agent_loop` returns `AgentLoopResult`. Both expose the retained
state/messages, owning error, `TerminalOutcome`, and final `EvidenceHealth`;
`into_execution_result` is the explicit compatibility conversion. An
`AgentRunResult` additionally owns the post-loop lifecycle: it reports
`AgentRunLifecyclePhase`, pairs `begin_compaction` with `finish_compaction`,
and completes evidence through `finalize_evidence` or `abandon_evidence`.

## Sessions and Compaction

Session storage is append-only JSONL:

- Current writers emit a `SessionHeader` at `version = 2` with the required
  exact `RuntimeInputBinding`. Each entry is an envelope classified as
  `required` or `ignorable_observation`.
- Session entries include `MessageEntry`, `CompactionEntry`, `LeafEntry`,
  `ExtensionStateEntry`, `SessionInfoEntry` (`session_info`),
  `ModelChangeEntry` (`model_change`), `ThinkingLevelChangeEntry`
  (`thinking_level_change`), `LabelEntry` (`label`), and
  `BranchSummaryEntry` (`branch_summary`). The metadata entries do not advance
  the content tip or enter provider context; `branch_summary` is injected into
  reconstructed LLM context as a metadata-parented message by
  `session_context::reconstruct_context`.
- Unknown required version 2 envelopes, corrupt input, and unsupported
  versions fail closed. Unknown ignorable-observation envelopes are skipped;
  reader recovery records corrupt middle entries and skips truncated trailing
  lines.
- The version 1 reader is historical and read-only: it never rewrites source
  bytes. The Reference Product can resume or fork a v1 session only after a
  uniquely provable route normalization, and before execution creates and
  adopts a parented version 2 child with the exact current binding. Missing or
  ambiguous routes fail before provider or tool dispatch.
- `session_branch::SessionTree` reconstructs active branches from `parent_id`
  links and the latest `LeafEntry`.

Compaction primitives include threshold/manual/overflow reasons,
`CompactionEngine::should_compact`, `CompactionEngine::compact`, and
`CompactionHooks` for custom summary generation. `opi-coding-agent` owns the
higher-level coordinator that connects these primitives to persisted CLI
sessions.

## SDK and RPC Command Contract

`sdk` (`SDK_SCHEMA_VERSION = 3`) defines the unstable 0.x command set shared by
RPC JSONL mode and embedders. Each command
carries an optional `id` echoed on its response; RPC emits one `response` per
command, carrying `command`, `success`, optional `id`/`error`, optional
structured `error_code` (e.g. `unsupported_trace_request`), and optional `data`.

Structured `error_code` values are limited to runtime-contract failures:

| `error_code` | Meaning |
|---|---|
| `unsupported_trace_request` | `trace` was requested when the run has no evidence recorder. |
| `agent_busy` | A run is already active, or a runtime-state mutation was attempted while running. |
| `harness_unavailable` | The RPC runner has no attached `CodingHarness`. |
| `compaction_failed` | Manual compaction returned an error. |
| `extension_command_not_handled` | No registered extension handled the requested command. |

Idle capability errors from `set_model` and `set_thinking_level` remain
free-text validation failures and do not carry `error_code`.

Command-state contract (the runtime guard, not the parse layer):

| Command | Idle | While running |
|---|---|---|
| `prompt` / `continue` | accepted → spawns a run; async events follow | rejected (`agent is already running; use steer or follow_up to queue messages`) |
| `abort` | successful no-op | cancels the active run, success |
| `steer` | queued on the harness | queued on the active control handle |
| `follow_up` | queued on the harness | queued on the active control handle |
| `set_model` | validated (same provider, known model, thinking revalidation) | rejected (`cannot change model while agent is running`) |
| `set_thinking_level` | validated (`off|low|medium|high`, model supports it / budget) | rejected (`cannot change thinking level while agent is running`) |
| `compact` | manual compaction (result + diagnostic) | rejected (`cannot compact while agent is running`) |
| `session_info` | returns model / resources / session_id | rejected (`cannot query session info while agent is running`) |
| `extension_command` | dispatched to the registry (data / `not handled` / error) | rejected (`cannot dispatch extension command while agent is running`) |
| `trace` | the run's evidence records, or `unsupported_trace_request` | allowed (per-run snapshot) |
| `quit` | success + shutdown | success + shutdown (waits for an active run to clean up) |

- A rejected mutating command is dropped, never queued or partially applied: a
  busy `set_model` / `set_thinking_level` / `compact` leaves the running turn and
  its configuration untouched.
- `steer` and `follow_up` are the only commands that queue during a run; `steer`
  is delivered before the next provider request, `follow_up` when the agent would
  otherwise stop.
- Malformed or unknown commands fail as a structured `parse` response, not a
  silent drop.
- `abort` while running is the same observable cancellation as interactive abort
  and shutdown (see Cancellation).

## SDK, Extensions, Diagnostics, and Proxy

- `sdk` defines schema-versioned command/response types shared by RPC JSONL
  mode and embedders. `SDK_SCHEMA_VERSION` is `3`.
- `extension` provides `Extension` and `ExtensionRegistry` for lifecycle hooks,
  custom tools, custom commands, event observers, extension state, custom
  providers, and model overrides.
- `diagnostic` and `diagnostic_sink` provide typed diagnostics with redaction
  helpers for public JSON/text boundaries.
- `evidence` carries the storage-neutral evidence sink, health, identities, and
  the resolved-execution manifest for the latest run when a caller opts in.
- `streaming_proxy` forwards JSONL commands/events over arbitrary
  `BufRead`/`Write` transports, emits a `proxy_ready` header, buffers events,
  supports cancellation, and redacts common secret patterns by default.

The evidence lifecycle is explicit: `EvidenceSink::setup` precedes ordered
`emit` calls, artifacts pass through `finalize_artifact`, and only a validated
immutable `FinalizedManifest` reaches `finalize_run`. An unpublishable run is
closed through `abandon_run`; `AgentRunResult` invokes that path fail-closed for
an unfinalized lifecycle. Evidence and manifest facts are typed (including
route/auth provenance, tool authorization/outcome, session binding,
measurements, and terminal outcome), while product/embedder identities such as
`AssemblyIdentity` and `CapabilityIdentity` remain validated opaque strings.
`RunId` is an opaque UUIDv7 and serializes/parses as its canonical hyphenated
string; run-local turn/call/sequence identities do not expose constructors.

All SDK/RPC/proxy surfaces are unstable 0.x APIs. Clients should check schema
versions and pin exact crate versions when needed.

## API Surface Classification

`opi-agent` is a 0.x crate. Public items fall into three tiers:

| Tier | Meaning |
|---|---|
| supported 0.x | Documented and contract-tested; may still change across 0.x with a changelog entry. |
| unstable internal | Public only because crate layout requires it; documentation warns consumers to pin versions. |
| candidate removal | Should be hidden, moved, or removed before a stronger API claim. |

| Surface | Tier | Notes |
|---|---|---|
| `Agent` | supported 0.x | Stateful loop wrapper; contract-tested. |
| `agent_loop` | supported 0.x | Core async entry point; runtime event-order contract tested. |
| `AgentRunResult`, `AgentLoopResult`, `AgentRunLifecyclePhase`, `PendingCompaction` | supported 0.x | Must-use typed execution/lifecycle results; callers inspect actual outcome and evidence health before explicit conversion or finalization. |
| `AgentHooks` | supported 0.x | Message conversion, tool hooks, turn control and preparation transactions. |
| `AgentLoopConfig`, `AgentLoopContext`, `AgentError`, `AgentMessage` | supported 0.x | Required by the supported low-level `agent_loop` entry point. |
| `Tool`, `ToolDef`, `ToolResult`, `ToolError`, `ExecutionMode` | supported 0.x | JSON-Schema tool contract plus result/error/scheduling types used by embedders. |
| `RegisteredTool`, `ToolRegistry`, `ToolAuthorizer`, `CapabilityIdentity` | supported 0.x | Product-neutral trusted registration, validated opaque capability identity, provider-visible projection, and fail-closed per-invocation authorization. Product policy and built-in capability constants are supplied by the product/embedder, not Agent Core. |
| `AgentEvent`, `AgentEventSink` | supported 0.x | In-process runtime event stream; `AgentEvent` is `#[non_exhaustive]` because new variants may arrive across 0.x. |
| `AgentSessionEvent` | unstable internal | `opi --json` wire protocol (`NDJSON_SCHEMA_VERSION = 2`, owned by `opi-coding-agent`); `#[non_exhaustive]`. Check the schema version. |
| `SessionEntry` | unstable internal | Session JSONL storage layout; lives at `session::SessionEntry`, not re-exported at the crate root; `#[non_exhaustive]`. |
| `Extension`, `ExtensionCommand`, `ExtensionError`, `ExtensionHookResult`, `ExtensionRegistry` | unstable internal | Extension lifecycle and composition surface; the `extension` module marks it `# Unstable`. |
| `SdkCommand`, `SdkResponse`, `SDK_SCHEMA_VERSION` | unstable internal | RPC/SDK command model (`SDK_SCHEMA_VERSION = 3`); the `sdk` module marks it unstable 0.x. |
| `StreamingProxy`, `ProxyConfig`, `ProxyEvent`, `ProxyHandler`, `SecretRedactor`, `StreamingProxyError` | unstable internal | Streaming-proxy primitives; the `streaming_proxy` module marks them unstable 0.x. |
| `Diagnostic`, `DiagnosticPayload`, `RedactionMode`, `Severity`, `redact`, `redact_text`, `DiagnosticSink`, `NullSink`, `RecordingSink` | unstable internal | Diagnostic payload and sink plumbing used by runtime surfaces; current contract is redaction/schema-version behavior, not a stable API shape. |
| `EvidenceSink`, `EvidenceRecorder`, `InMemoryEvidenceSink`, `NoopEvidenceSink`, `EvidenceRecord`, `ManifestCandidate`, `FinalizedManifest`, `RuntimeInputBinding`, `EvidenceHealth`, `IdentityAllocator`, `RunId` | unstable internal | Product-neutral typed evidence contract: storage-neutral finalize/abandon lifecycle, validated resolved-execution facts, opaque identities, and canonical UUIDv7 run identity. The `evidence` module is unstable 0.x. |
| `agent::ArmedAgentRun` and doc-hidden `Agent::{arm_run,control_handle_for_run,*_armed}` | unstable internal | One-operation cancellation generation used by product preflight; stale/foreign generations return `AgentError::InvalidArmedRun`. |
| `HarnessError`, `HarnessResult`, `SavePoint`, `PendingWriteQueue`, `PendingWrite`, `PendingWriteKind`, `SessionRepo`, `SessionFacade`, `JsonlSessionRepo` | unstable internal | Generic session-facade/repo orchestration seam; the `harness` module is unstable 0.x. |

The table above names every supported crate-root `pub use` from `src/lib.rs`.
Public modules may expose additional items through module paths; unless those
items are named as supported 0.x surfaces here, they are unstable internal 0.x
APIs.

There is no stable 1.0 API promise. Stability is enforced today by
`#[non_exhaustive]` on `AgentEvent`, `AgentSessionEvent`, `SessionEntry`, and
the evidence/hook result enums, and by module-level `# Unstable` / `unstable 0.x`
prose on `sdk`, `streaming_proxy`, `extension`, and `evidence`. The preflight and
armed-run methods listed above are intentionally `#[doc(hidden)]` internal
surfaces; this controls documentation visibility, not API stability. There is no
compiler-enforced `#[unstable]` gate, so embedders should rely only on the
supported 0.x classification above and pin exact crate versions. The evidence
sink lifecycle is the capture seam.

Agent state is replaced atomically as one validated `NextTurnState`. Embedders
provide immutable `RegisteredTool`s plus a `ToolAuthorizer` at construction.

## Non-Goals

The crate stays 0.x and the `harness` seam is internal-only. The following
remain explicitly out of scope and are not claimed:

- No stable 1.0 public API promise (surfaces stay 0.x).
- No TypeScript extension API compatibility.
- No package ecosystem expansion or package marketplace.
- No additional `opi-agent` extension-adapter kind beyond `process-jsonl`
  (`opi-extension-jsonl-v1`); `command.execute` is a separate
  `opi-coding-agent` / `opi-protocol` surface.
- No web UI product work.
- No credential store, login presenter, or vendor OAuth flow implementation in
  `opi-agent`; those remain owned by `opi-ai` contracts and
  `opi-coding-agent` product wiring.
- No in-core plan mode, sub-agent, todo, permission popup, or MCP runtime.
- No shared `opi-types` crate.
- No unjustified public type migration between crates.
- No rewrite of the whole agent loop unless a contract test proves the current
  shape cannot satisfy the required behavior.

## Public Modules

`agent`, `authority`, `compaction`, `diagnostic`, `diagnostic_sink`, `event`, `extension`,
`harness`, `hooks`, `loop_types`, `message`, `sdk`, `session`, `session_branch`,
`session_context`, `session_event`, `streaming_proxy`, `tool`,
`evidence`, and `validation`.

The crate root re-exports the most common runtime types, including `Agent`,
`Tool`, `ToolResult`, `ToolError`, `ExecutionMode`, `AgentHooks`, `AgentEvent`,
`AgentSessionEvent`, `AgentLoopConfig`, `SdkCommand`, `SdkResponse`, and
`ToolDef`.

## Testing Support

Use `opi_ai::test_support::MockProvider` with custom `Tool` implementations for
deterministic loop tests. Tests that touch session storage should use isolated
temporary directories.

## License

MIT. See the workspace [LICENSE](../../LICENSE).
