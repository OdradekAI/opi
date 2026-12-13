# HTTP, streaming, and deferred responses

[简体中文](transport.zh.md) · [SDK quick start](../README.md#quick-start)

## Configure a proxy or custom CA

`HttpClient::new()` connects directly. To use proxy variables from the
environment, pass `proxy_from_env()` to the builder. For a fixed proxy or
bypass list, pass an explicit `ProxyConfig`. Build the client once and pass
an `Arc<HttpClient>` to registration to share the pool between requests.
A `host:port` bypass rule applies only to that destination port, including
the HTTPS default port when the URL omits it.

### TLS trust when migrating from Pi

The default client loads the full bundled Node v22.19.0 CA set. The public
Z.AI Coding CN endpoint can use this default with the usual model credential.
Existing private CAs can be selected when building a client.

| Pi configuration | Rust client configuration |
| --- | --- |
| Node's bundled roots | `HttpClient::new()` or `TlsOptions::new()` |
| `NODE_EXTRA_CA_CERTS` | Read that PEM file and pass its bytes to `TlsOptions::with_extra_roots_pem` to extend the bundled roots. |
| `NODE_USE_SYSTEM_CA=1` or `--use-system-ca` | Select `TlsOptions::use_host_system_roots()` to take a snapshot of the system roots. Node adds system roots to its bundled set. This Rust option uses the system source alone. |
| An explicit replacement CA bundle | Pass PEM bytes to `TlsOptions::with_explicit_roots_pem`. |

The default Rust profile ignores ambient certificate variables. In the
selected system profile, `SSL_CERT_FILE` and `SSL_CERT_DIR` can override the
system source. An empty or unavailable system root set returns a typed build
error. A selected root set still requires certificate, hostname and time
verification. Each explicit configuration applies to its client.

This example uses the process proxy settings and extends the bundled roots
with a private CA from PEM bytes.

```rust
use opi_ai::http::{HttpClient, HttpClientBuilder, proxy_from_env};
use opi_ai::tls::TlsOptions;

pub fn client_for_proxy(ca_pem: &[u8]) -> Result<HttpClient, Box<dyn std::error::Error>> {
    let tls = TlsOptions::new().with_extra_roots_pem(ca_pem)?;
    Ok(HttpClientBuilder::new()
        .proxy(proxy_from_env())
        .tls(tls)
        .build()?)
}
```

Proxy, redirect and TLS settings apply to that client. WebSocket upgrades
share proxy and TLS settings and reject redirects. `HttpClientBuilder::build()`
reports invalid configuration at setup.
Use `Request::timeout` to set a request timeout within the adapter's transport
rules.

Built-in Bedrock also reads proxy settings from the registered `AuthContext`
when the supplied client has no proxy URL. It selects `HTTP_PROXY` or
`HTTPS_PROXY` by model URL scheme, then `ALL_PROXY`, and applies `NO_PROXY`
to the model authority. Credential-scoped proxy values take precedence over
ambient values. The provider-scoped AWS service client keeps its own trust
roots and never inherits a model client identity.

Built-in Bedrock freezes the retry policy once per logical call after
credential resolution. A parseable `AWS_MAX_ATTEMPTS` from the registered
`AuthContext` takes precedence over `max_attempts` from the selected AWS
shared profile. A missing or unparseable profile value leaves the default
of three attempts. The budget includes the initial send. A model TLS
certificate rejection ends acquisition after the first attempt and returns a
network error.

`AWS_RETRY_MODE` from the same context takes precedence over `retry_mode`
from the selected profile whenever the variable is present, including an
empty value. The exact value `adaptive` enables throttling-based send rate
limiting. All other values select `standard`. Shared config entries override
shared credentials entries per key. A custom context that filters raw
values in `env` can expose them through `AuthContext::env_raw`.

Built-in retries use the Pi 1.6.1 published lock's Smithy constants. The
first full-jitter backoff uses a 50 ms bound for transient failures and
1,000 ms for throttling, with exponential growth up to 20 seconds.
`SMITHY_NEW_RETRIES_2026` has no effect on the built-in constants. An explicit
policy passed to `Models::prepare_call_with_policy` supplies its own settings.
[AWS profile selection](provider-auth.md#aws-profile-and-metadata-credentials)

When a response includes both `retry-after` and `x-amz-retry-after`, Bedrock uses
the first field the transport delivers. For repeated `retry-after` fields it
uses the first value. Repeated `x-amz-retry-after` fields make that hint
unusable, as in the pinned Smithy Node transport. An unusable first hint
leaves the jittered delay in effect. `retry-after` accepts seconds or an
HTTP date and `x-amz-retry-after` supplies milliseconds. Backoff is
cancellable before the next send.

When registering `BedrockConverseStreamChatApi`, use
`BedrockProvider::with_retry_config` to supply the mode, budget and backoff
flavor. Set `SmithyRetryConfig::smithy_2026` to select the 2026 constants.
Native, direct and simple calls through `Models` use the same policy.
Each logical call has one retry owner and reuses its resolved or injected
credentials for every attempt. The low-level
`BedrockWireAdapter::stream_simple` dispatches one prepared attempt.
`Models::prepare_simple_call_with_retry_limits` lets embeddings such as
Agent cap extra sends while keeping the resolved Smithy strategy. The
effective budget uses the smaller of the caller and provider limits.

Each logical call starts with 500 retry tokens. The 2026 policy charges
14 for a retryable transient failure and 5 for throttling. A successful
handoff returns the last retry's cost or adds 1 after an initial send, up
to 500. In adaptive mode, after the first throttle, the adapter checks
the bucket after backoff and rechecks it when its wait ends. It debits
one token when available. `RetryAdmission::delay_ms` gives the backoff.
Cancellation also interrupts the subsequent send-token wait.

A preferred strict-tool limit rejection can admit one rebuilt Bedrock command.
It removes strict mode from preferred tools, keeps required tools strict, and
runs the payload callback for the new body. Both commands share the call's
retry quota and adaptive limiter. Each command starts at attempt 1 with a
fresh `amz-sdk-invocation-id` and the configured attempt limit. Retries of
that command keep its ID. The rebuilt command checks for a send token after
the payload callback.
If the rebuilt command receives a retryable response and the caller cancels
during backoff, the SDK's typed cancellation retains the strict-tool diagnostic
and suppresses the next send.

Anthropic and Bedrock share a process-wide record of strict-tool limit
rejections keyed by the exact `session_id`. Later calls in that session
send preferred tools without strict mode from the first request, keep
required tools strict, and emit no new fallback diagnostic. Each call reads
the record as it builds its first payload and keeps that choice for retries.
Calls without a session ID always start with their configured tool preferences.
The record retains up to 10,000 IDs and evicts the oldest entry on overflow.
Bedrock recognizes modeled validation rejections on client-error statuses,
including when a gateway uses 422. HTTP 401/403 remain authentication
failures, and 429 remains governed by the retry strategy. Anthropic reports
the downgrade on the rebuilt attempt even if it fails before streaming.

Bedrock uses a present `x-amzn-errortype` header first, then a
case-insensitive JSON `code` key, then `__type`. A present empty or unusable
entry takes precedence over lower sources. The response callback runs before
the body read, which is limited to 8 KiB and one second or a shorter request
timeout. Malformed JSON leaves classification to the HTTP status. Public
errors expose only known service names and redacted details. HTTP 401 and 403
return a terminal `AuthFailed`.

Built-in Vertex ADC reads `HTTPS_PROXY` in preference to `HTTP_PROXY` for
credential URLs and accepts lowercase names. Its `NO_PROXY` matches the
credential URL, origin, hostname or dotted domain suffix. An explicitly
empty `NO_PROXY` supplies an empty bypass list. Only an unset `NO_PROXY`
falls back to `no_proxy`. If a custom `AuthContext::env` filters empty
values, implement `AuthContext::env_raw` to expose them. When a proxy is
selected, both HTTP and HTTPS credential URLs use CONNECT. HTTPS credentials
are sent only after the credential client verifies the server inside the
tunnel. An HTTPS proxy is also verified before CONNECT. The model request
uses the supplied model client. See the [credential transport configuration](provider-auth.md).

## Finish or cancel a chat call

- Call `Models::stream_simple` on Tokio to start chat and iterate its
  `ChatCall`. Render deltas as they arrive. Use `Done` for the finished
  message or await `call.result()` for the same execution's outcome.
  Both become available at the accepted terminal. The execution continues
  draining the source and settling request telemetry. Await
  `call.result_after_cleanup()` or read through public EOF to join that work.
- For Chat Completions, `finish_reason` can precede final usage or a late
  error. Wait for the SDK's `Done` before taking action on the final result.
  On errors, `CallFailure::cause()` provides the typed error and `message()`
  provides the partial response. A successful response can also have
  `AssistantMessage::raw_stop_reason` alongside its normalized `stop_reason`.
- On OpenRouter Chat Completions, a distinct upstream finish reason is
  recorded alongside the normalized reason in `raw_stop_reason`. A `stop`
  with an upstream failure and no visible text or tool call surfaces as a
  stream failure after open blocks close. The whole-call retry classifier
  recognizes this failure after the model request has completed.
- Clone the request's `cancel` token before dispatch and cancel it to stop
  the call. If you own the `ChatCall`, use `abort().await` to stop and join it.
  Dropping the reader or result waiter can leave the task running. Local
  cancellation reports `Aborted` and a typed `Cancelled` cause when it
  interrupts a request before its terminal. Aborting after the terminal
  releases the source and returns the committed outcome.
- Anthropic, OpenAI Chat and Responses, and Azure Responses can deliver
  text or reasoning from a frame whose raw callback completed as the
  token was cancelled. OpenAI Chat also ends open text and reasoning blocks
  before the cancellation error. Wait for `Done` before dispatching tools.
- When you close a session, await
  `models.cleanup_session_resources(Some(session_id))` to forget its strict-tool
  limit and release its pooled Codex resources in that `Models` instance.
  `None` forgets all strict-tool limits, including an explicit empty ID, and
  releases all owned Codex session resources. `Some("")` returns
  `EmptySessionId` with zero effects. The report counts confirmed connection
  effects for active and retired registrations.
  Forgetting a strict-tool limit clears the current entry. Cancel and finish
  active requests first when closing the session. An in-flight request that
  later observes a qualifying rejection can write the entry again.

Re-registering a shared Faux handle uses the same cleanup namespace.
A replaced or removed registration remains eligible for cleanup while a
route, a captured call or outstanding cleanup still owns its resources.
Whole-collection cleanup releases detached namespaces after confirming
their effects. The HTTP connection pool belongs to its shared `HttpClient`.
Drop the last client owner to release client-scoped transport tasks.

See [failure handling and callbacks](utilities.md#inspect-requests-and-handle-failures)
for retry and diagnostics.

## WebSocket Upgrade

For Codex, set `Request::transport` to `TransportPreference::Sse` to use
SSE only. `Auto`, `Websocket` and `WebsocketCached` can reuse an idle WebSocket
for the same session, account and endpoint. `Auto` and `WebsocketCached` send
`previous_response_id` and the new input when the last cached exchange exactly
matches the projected prefix and the other request fields match. `Websocket`
sends full input and leaves the cached prefix in place on successful connection
reuse. A separate SSE call leaves that socket's cached prefix in place.
Each session and account can retain one
idle socket. The pool retains up to 64 idle sockets across sessions and
accounts for one `Models` resource namespace. Capacity retires the
least recently returned socket. Five minutes idle also retires a socket.
Retirement drops its continuation and starts a bounded Close exchange.
Acquiring a connection also checks its 45-minute total age. The next call
after eviction, expiry or cleanup opens a new socket with full input when
WebSocket is selected. Explicit cleanup joins any Close exchange already in
progress for the selected session.

Codex requires a resolved Bearer credential with an account ID before the
header transform or payload callback. Both transports apply the managed
headers after the transform. Supplying a managed header on the request or
from the transform fails locally. On the WebSocket path HTTP 401 and 403
report revoked credentials, 429 reports rate limiting, and 408 or 504
reports a timeout. A local connect deadline also ends the call with a
timeout. A transport mismatch such as HTTP 426 can fall back to SSE.

Codex reads complete WebSocket messages in socket order across text and
binary opcodes. Fragments are reassembled before decoding, including when a
Ping arrives between fragments. Text uses strict UTF-8 and binary uses UTF-8
with replacement characters. Codex removes one leading UTF-8 BOM per message
and ignores empty decoded messages without extending the idle deadline. A
message with invalid JSON ends the call at that point with a stream error.

Codex allocates a public text slot when the provider announces its message
item. Interleaved text and refusal deltas use that item's slot on both
WebSocket and SSE. `TextEnd` follows its item completion. A successful
terminal closes any text blocks that are still open. The final assistant
message and full replay retain the order of the item announcements, with
the final parts in the provider's declared order.

Codex replays text signatures for the same API, provider and requested model.
Keep the signature string with the stored text block. Both legacy item IDs
and structured v1 signatures can be replayed. A v1 signature can carry the
`commentary` or `final_answer` phase. Empty or missing IDs use a generated ID
based on the message and text block positions. IDs longer than 64 UTF-16
code units use a deterministic short hash. History from a different route or
with unknown wire provenance retains the visible text and uses a generated ID
without a phase. Continuation compares the projected items, so changing a
signature's encoding alone can leave the prefix eligible.

A continuation belongs to its socket. Before content block or tool events are
delivered, `previous_response_not_found` permits one fresh connection with
full input. An output-free `websocket_connection_limit_reached` permits
one fresh connection before that attempt's first ordinary event. The two
allowances are independent. A second continuation rejection is terminal.
A second pre-event connection-limit rejection can fall back to SSE.

SSE emits `Start` after the successful response-header callback. WebSocket
emits it on the first ordinary provider event after its raw callback. A logical
call emits at most one `Start` across recovery attempts. Before provider events,
a transport loss can fall back to SSE. A loss after stream start returns the
partial response and a terminal error. A remembered fallback sends
subsequent requests in that session to SSE. One namespace retains up to
1,024 marks and 1 MiB of UTF-8 session keys. A mark expires five minutes after
the failure that recorded it. Reads do not extend the lifetime. Capacity evicts
the oldest marks. Await targeted or global session cleanup to clear the
selected marks immediately. Once cleared or expired, a WebSocket preference
can try a fresh upgrade. Cancelling an active WebSocket retires the
connection through a bounded Close exchange. A nonzero
`Request::timeout` bounds the WebSocket wait for the next application message.

The SSE leg sends the full frozen payload. The default permits no extra
POSTs. With explicit retry limits, transient failures before a successful
response head can send up to the configured number of extra POSTs.
`retry-after-ms` precedes `Retry-After`. The retry delay bound applies to a
server hint. Without a hint, backoff starts at one second and doubles.
On 429, a bounded read recognizes terminal quota responses and reports a
fixed diagnostic.
`on_payload` runs once for an admitted logical call. `on_response` runs once
per received SSE HTTP head. A call that selected a WebSocket-family transport
spends the SSE budget inside the same call. With explicit SSE, the prepared
entry exposes the retry admission to its caller. Cancellation releases the
pending send or response and interrupts backoff before another POST.

Both transports carry the initial nonempty system prompt in `input`.
When native tool changes are enabled, the initial `additional_tools` item
precedes the prompt. The model's compatibility controls its `developer` or
`system` role. Both affinity headers use the explicit session ID. A positive
`max_tokens` becomes `max_output_tokens` with a minimum of 16 on models that
support the field.

Custom transports can use `opi_ai::ws::upgrade` with
`websocket-compression` for the public Upgrade handshake. Normal
`Models` calls select the adapter's transport.

## Deferred transport semantics

A backend that you attach with `Models::register_deferred_api` can return
`StopReason::Deferred` from `submit_deferred`. Persist the message's
`DeferredHandle` from `message.deferred` if the app will resume the job later.
The handle identifies the provider, model and API. Reattach a compatible
backend when reopening the app.

| What the app needs | API | When it returns |
| --- | --- | --- |
| Fetch once and receive the outcome | `fetch_deferred(&handle, call).await` | The first poll schedules the fetch. The outcome is available at the first terminal. |
| Read events from one fetch | `stream_deferred(&handle, call)` | Schedules the fetch immediately on Tokio and returns a `ChatCall`. The terminal ends public iteration. `result()` can return while the source is still open. |
| Fetch once and await local cleanup | `stream_deferred(&handle, call).result_after_cleanup().await` | Joins source release and settlement of the poll observer. |
| Request cancellation of the remote job | `cancel_deferred(&handle, cancel_call).await` | Performs a separate best-effort remote cancel. |

A default `DeferredFetchCall` uses `wait_ms: 0` for a single status check.
A positive value is the backend's long-poll budget. A pending fetch returns
`Deferred` again. Use its handle and `poll_after_ms` hint to schedule another
fetch. To reject expired handles locally, pass the current Unix time in
milliseconds via `now_ms`. A caller can check routing and expiry before fetch
with `Models::validate_deferred_handle`. Without a clock value, the backend
handles expiry.

The execution keeps draining the source and settles poll telemetry after
release, even if the caller drops the `ChatCall` or its polled result waiter.
Use `DeferredFetchCall::cancel` to stop the local fetch or pending drain.
Before the terminal, local cancellation returns a typed `Cancelled` cause
and an `Aborted` message. After the terminal, it preserves the committed
outcome. The same handle can be fetched again after local cancellation.
Use `cancel_deferred` to ask the backend to cancel the remote job. A later
fetch goes back to the backend to learn the job's state.
