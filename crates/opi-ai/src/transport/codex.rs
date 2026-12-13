//! Real Codex WebSocket transport (task 20.16, DEL-07 / RDF-24).
//!
//! This module owns the production path from the Codex adapter through the
//! source-qualified strict Upgrade bridge ([`crate::ws`]) into the private
//! frame/PMD/IO protocol owner ([`crate::ws::io::Driver`]): framing, PMD with
//! the negotiated window, the `response.create` text frame, the shared
//! Responses event mapper (identical public events to the SSE transport),
//! explicit client Close, and active/idle cancellation.
//!
//! Transport policy mirrors the reviewed source: the effective transport is
//! resolved first (omitted and explicit `Auto` follow the same delta rules);
//! a delta request is only sent when the non-input fields are unchanged and
//! the previous full input plus the actual response items form an exact
//! prefix of the new input, otherwise the full input is sent; a continuation
//! is published only after a successful terminal with a response id.
//! Reuse checks immediately readable input before the next create. Complete
//! idle application messages are discarded, and incomplete input retires the
//! connection with its continuation.
//! After `response.created` establishes a distinct current ID, terminals
//! naming the previous response on the same socket stay outside the call.
//! Exact recovery codes in `error` and `response.failed` share the same
//! budgets. `previous_response_not_found` allows one full-input retry
//! before public output. `websocket_connection_limit_reached` allows one
//! reconnect before the first typed provider event, then SSE on a second
//! such rejection. Pre-event transport loss also admits SSE fallback.
//! The application idle deadline spans control frames and Pong writes.
//! Expiry retires the socket and marks the session for SSE. A call that
//! received a provider event ends with its partial result.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::FutureExt;
use futures_util::future::{BoxFuture, Shared};
use tokio_util::sync::{CancellationToken, DropGuard};

use crate::api::shared::openai_responses::{
    ParsedEvent, ResponsesEvent, ResponsesMapper, ResponsesWireTools, codex_stream_error,
};
use crate::callbacks::RequestCallbacks;
use crate::codex_resources::{GenerationGuard, GenerationPhase};
use crate::http::HttpClient;
use crate::message::AssistantMessage;
use crate::provider::{ProviderError, ProviderErrorSummary, TransportPreference};
use crate::replay::ReplayRoute;
use crate::retained_sessions::{Clock, RetainedSessions, RetentionTimer};
use crate::stream::{AssistantStreamEvent, ProducerSnapshot, send_or_cancel};
use crate::ws::{self, WsUpgradeError};

use crate::providers::openai_codex::PROVIDER_ID;

const RESPONSES_PATH: &str = "/codex/responses";

type Driver = crate::ws::io::Driver<reqwest::Upgraded>;

/// Source-pinned WebSocket beta header (replaces the SSE
/// `responses=experimental` value on the WebSocket handshake).
const OPENAI_BETA_RESPONSES_WEBSOCKETS: &str = "responses_websockets=2026-02-06";
/// Source-pinned WebSocket connect timeout.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Source-pinned maximum pooled connection age.
const MAX_CONNECTION_AGE: Duration = Duration::from_secs(45 * 60);
/// Source-pinned lifetime of an unused pooled connection.
const MAX_IDLE_TIME: Duration = Duration::from_secs(5 * 60);
/// Maximum idle sockets across all sessions and accounts in one namespace.
const MAX_IDLE_CONNECTIONS: usize = 64;
const FALLBACK_CAPACITY: usize = 1_024;
const FALLBACK_BYTES: usize = 1024 * 1024;
const FALLBACK_TTL: Duration = Duration::from_secs(5 * 60);
/// Bound work on a peer sending unsolicited frames while idle.
const MAX_IDLE_MESSAGES: usize = 16;
/// Budget for the explicit client Close after a completed temporary
/// connection. The ws owner accepts only absolute deadlines; this bounds the
/// handshake without waiting on an unresponsive peer forever.
const CLOSE_BUDGET: Duration = Duration::from_secs(30);
const MISSING_RESPONSE_CODE: &str = "previous_response_not_found";
const CONNECTION_LIMIT_CODE: &str = "websocket_connection_limit_reached";

/// Session-scoped pooled WebSocket transport state with continuation state and
/// the per-session WS→SSE fallback marker.
pub(crate) struct WsTransportState {
    connections: Mutex<ConnectionPool>,
    fallback_sessions: Arc<RetainedSessions<()>>,
    pending_closes: Mutex<PendingCloses>,
    /// Resource generation registry (task 20.17): every WS-family call
    /// registers one generation before wire work; cleanup cutoffs cancel
    /// the matching old work and await its local exits.
    resources: std::sync::Arc<crate::codex_resources::ResourceRegistry>,
}

impl Default for WsTransportState {
    fn default() -> Self {
        Self {
            connections: Mutex::default(),
            fallback_sessions: Arc::new(RetainedSessions::new(
                FALLBACK_CAPACITY,
                FALLBACK_BYTES,
                FALLBACK_TTL,
                Clock::Tokio,
            )),
            pending_closes: Mutex::default(),
            resources: Arc::default(),
        }
    }
}

type PoolKey = (String, String);

#[derive(Default)]
struct ConnectionPool {
    slots: HashMap<PoolKey, PoolSlot>,
    idle: usize,
    next_release: u64,
}

impl ConnectionPool {
    fn remove(&mut self, key: &PoolKey) -> Option<PoolSlot> {
        let removed = self.slots.remove(key)?;
        self.idle -= usize::from(removed.idle.is_some());
        Some(removed)
    }

    fn evict_oldest(&mut self) -> Option<(String, Driver)> {
        if self.idle < MAX_IDLE_CONNECTIONS {
            return None;
        }
        let key = self
            .slots
            .iter()
            .filter(|(_, slot)| slot.idle.is_some())
            .min_by_key(|(_, slot)| slot.release_order)
            .map(|(key, _)| key.clone())
            .expect("the idle count tracks pool entries");
        let driver = self.remove(&key).unwrap().idle.unwrap().driver;
        Some((key.0, driver))
    }
}

type SharedClose = Shared<BoxFuture<'static, Result<(), String>>>;

#[derive(Default)]
struct PendingCloses {
    next_id: u64,
    jobs: HashMap<u64, PendingClose>,
}

struct PendingClose {
    session: String,
    future: SharedClose,
    selected_by_cleanup: bool,
}

impl PendingCloses {
    fn insert(
        &mut self,
        session: String,
        close: BoxFuture<'static, Result<(), String>>,
    ) -> CleanupClose {
        self.next_id += 1;
        let future = close.shared();
        self.jobs.insert(
            self.next_id,
            PendingClose {
                session,
                future: future.clone(),
                selected_by_cleanup: false,
            },
        );
        CleanupClose {
            id: self.next_id,
            future,
        }
    }
}

pub(crate) struct CleanupClose {
    pub(crate) id: u64,
    future: SharedClose,
}

impl CleanupClose {
    pub(crate) async fn resolve(self) -> Result<(), String> {
        self.future.await
    }
}

impl WsTransportState {
    pub(crate) fn has_cleanup_work(&self) -> bool {
        // Generation exit follows publishing idle work. Hold the pool lock
        // while checking pending closes because an idle socket can move
        // directly from the former to the latter.
        if self.resources.has_cleanup_work() {
            return true;
        }
        let connections = self.connections.lock().unwrap();
        !connections.slots.is_empty()
            || !self.pending_closes.lock().unwrap().jobs.is_empty()
            || !self.fallback_sessions.is_empty()
    }

    /// Called under the generation cutoff lock. The state retains each Close
    /// separately from its waiters, so dropping one barrier cannot discard
    /// unfinished release or make another session wait for it.
    pub(crate) fn prepare_cleanup(
        &self,
        session: Option<&str>,
    ) -> (Vec<CleanupClose>, usize, Option<RetentionTimer>) {
        let drivers = self.take_cleanup_connections(session);
        let (cleared, timer) = self.fallback_sessions.cleanup(session);
        let mut pending = self.pending_closes.lock().unwrap();
        for (session, mut driver) in drivers {
            pending.insert(
                session,
                async move { silent_close(&mut driver).await }.boxed(),
            );
        }
        let jobs = pending
            .jobs
            .iter_mut()
            .filter(|(_, job)| session.is_none_or(|target| job.session == target))
            .map(|(&id, job)| {
                job.selected_by_cleanup = true;
                CleanupClose {
                    id,
                    future: job.future.clone(),
                }
            })
            .collect();
        (jobs, cleared, timer)
    }

    fn expire_idle(&self, key: &PoolKey, marker: &Arc<()>) -> Option<CleanupClose> {
        let mut connections = self.connections.lock().unwrap();
        let slot = connections.slots.get(key)?;
        if !Arc::ptr_eq(&slot.marker, marker) || slot.idle.is_none() {
            return None;
        }
        let PooledConnection { mut driver, .. } = connections.remove(key)?.idle?;
        // Publish while holding the pool lock so explicit cleanup can see
        // either the socket or the same Close job. No lock covers network IO.
        let close = async move {
            close_idle(&mut driver)
                .await
                .map_err(|fault| format!("idle Close handshake unconfirmed: {fault:?}"))
        };
        Some(
            self.pending_closes
                .lock()
                .unwrap()
                .insert(key.0.clone(), close.boxed()),
        )
    }

    async fn settle_automatic_close(&self, close: CleanupClose) {
        let id = close.id;
        let _ = close.resolve().await;
        self.finish_automatic_close(id);
    }

    fn finish_automatic_close(&self, id: u64) {
        let mut pending = self.pending_closes.lock().unwrap();
        // A started explicit barrier can be dropped after selecting this
        // job. Hold its result for retry while releasing the socket itself.
        if pending
            .jobs
            .get(&id)
            .is_some_and(|job| !job.selected_by_cleanup)
        {
            pending.jobs.remove(&id);
        }
    }

    /// Remove completed results only after the whole barrier has awaited its
    /// selected work. A dropped waiter leaves both successes and failures
    /// available for the next cleanup.
    pub(crate) fn finish_cleanup(&self, completed: &[u64]) {
        let mut pending = self.pending_closes.lock().unwrap();
        for id in completed {
            pending.jobs.remove(id);
        }
    }

    pub(crate) fn discard_cached_resources(&self) {
        drop(self.take_cleanup_connections(None));
        self.pending_closes.lock().unwrap().jobs.clear();
        self.fallback_sessions.cleanup(None);
    }
    pub(crate) fn registry(&self) -> &std::sync::Arc<crate::codex_resources::ResourceRegistry> {
        &self.resources
    }

    fn remember_fallback(&self, session: &str, lease: &GenerationGuard) -> bool {
        lease
            .with_live(|| self.fallback_sessions.insert(session.into(), (), 0))
            .is_some()
    }

    /// Remove the pooled connections matched by the cleanup selector.
    /// Returns the taken drivers to close. `None` matches everything.
    fn take_cleanup_connections(&self, session: Option<&str>) -> Vec<(String, Driver)> {
        let mut drivers = Vec::new();
        let mut connections = self.connections.lock().unwrap();
        if let Some(session) = session {
            let keys: Vec<_> = connections
                .slots
                .keys()
                .filter(|(pooled_session, _)| pooled_session == session)
                .cloned()
                .collect();
            for key in keys {
                if let Some(entry) = connections.remove(&key).and_then(|slot| slot.idle) {
                    drivers.push((key.0, entry.driver));
                }
            }
        } else {
            drivers.extend(
                std::mem::take(&mut connections.slots)
                    .into_iter()
                    .filter_map(|((session, _), slot)| Some((session, slot.idle?.driver))),
            );
            connections.idle = 0;
        }
        drivers
    }
}

struct PooledConnection {
    endpoint: String,
    driver: Driver,
    compression: bool,
    created_at: tokio::time::Instant,
    released_at: tokio::time::Instant,
    last_response_id: Option<String>,
    continuation: Option<WsContinuation>,
}

/// A busy reservation remains visible while its driver is outside the map.
/// Overlapping calls use temporary connections rather than replacing it.
struct PoolSlot {
    marker: Arc<()>,
    idle: Option<PooledConnection>,
    idle_timer: Option<DropGuard>,
    release_order: u64,
}

struct PoolReservation<'a> {
    state: &'a Arc<WsTransportState>,
    key: PoolKey,
    marker: Arc<()>,
}

impl PoolReservation<'_> {
    fn publish(&self, connection: &mut Option<PooledConnection>) -> Option<CleanupClose> {
        let cancel = CancellationToken::new();
        let (deadline, capacity_close) = {
            let mut connections = self.state.connections.lock().unwrap();
            let current = connections.slots.get(&self.key)?;
            if !Arc::ptr_eq(&current.marker, &self.marker) {
                return None;
            }
            // Publish the victim's Close under the pool lock. A concurrent
            // explicit cleanup can join this handshake even after eviction.
            let capacity_close = connections.evict_oldest().map(|(session, mut driver)| {
                self.state.pending_closes.lock().unwrap().insert(
                    session,
                    async move { silent_close(&mut driver).await }.boxed(),
                )
            });
            let release_order = connections.next_release;
            connections.next_release += 1;
            connections.idle += 1;
            let slot = connections.slots.get_mut(&self.key).unwrap();
            let entry = connection
                .take()
                .expect("publish the just-finished connection");
            let deadline = entry.released_at + MAX_IDLE_TIME;
            slot.idle = Some(entry);
            slot.idle_timer = Some(cancel.clone().drop_guard());
            slot.release_order = release_order;
            (deadline, capacity_close)
        };
        let state = Arc::downgrade(self.state);
        let key = self.key.clone();
        let marker = self.marker.clone();
        tokio::spawn(async move {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return,
                _ = tokio::time::sleep_until(deadline) => {}
            }
            if let Some(close) = state
                .upgrade()
                .and_then(|state| state.expire_idle(&key, &marker))
            {
                let id = close.id;
                let _ = close.resolve().await;
                if let Some(state) = state.upgrade() {
                    state.finish_automatic_close(id);
                }
            }
        });
        capacity_close
    }
}

impl Drop for PoolReservation<'_> {
    fn drop(&mut self) {
        let mut connections = self.state.connections.lock().unwrap();
        if connections
            .slots
            .get(&self.key)
            .is_some_and(|slot| slot.idle.is_none() && Arc::ptr_eq(&slot.marker, &self.marker))
        {
            connections.remove(&self.key);
        }
    }
}

#[derive(Clone)]
struct WsContinuation {
    last_full_body: serde_json::Value,
    last_input: Vec<serde_json::Value>,
    last_response_id: String,
    last_response_items: Vec<serde_json::Value>,
}

/// What the bounded WebSocket attempt loop should do next.
pub(crate) enum WsLoopOutcome {
    /// The public stream finished (terminal or delivered error).
    Done,
    /// Continue on SSE after a pre-event transport failure or exhausted
    /// connection-limit reconnect, with a fixed diagnostic reason.
    Fallback {
        reason: &'static str,
        start_emitted: bool,
    },
    /// Typed terminal failure to publish (partial preserved).
    Terminal(ProviderError),
}

/// How a failed WebSocket attempt classifies for the bounded loop.
enum AttemptFlow {
    RetryFullInput(ProviderError),
    Reconnect,
    Fallback(&'static str),
    IdleTimeout(Option<ProviderError>),
    TransportLost(ProviderError),
    Terminal(ProviderError),
}

/// One acquired connection: pooled entries carry their slot identity and
/// return to the map on success; temporary connections complete an explicit
/// client Close.
struct Acquired<'a> {
    reservation: Option<PoolReservation<'a>>,
    compression: bool,
    created_at: Option<tokio::time::Instant>,
    driver: Driver,
    last_response_id: Option<String>,
    continuation: Option<WsContinuation>,
}

fn ws_url(base_url: &str) -> String {
    let url = crate::api::shared::endpoint::join_endpoint(base_url, RESPONSES_PATH);
    if let Some(rest) = url.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = url.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        url
    }
}

/// Handshake headers for the WebSocket transport: the SSE `OpenAI-Beta` is
/// replaced by the websocket beta value, `accept`/`content-type` are dropped,
/// and `session-id`/`x-client-request-id` carry the websocket request id.
fn handshake_headers(
    bearer: &str,
    account_id: &str,
    request_id: &str,
    extra_headers: &[(String, String)],
) -> Vec<(String, String)> {
    let mut headers = vec![
        ("authorization".to_owned(), bearer.to_owned()),
        ("chatgpt-account-id".to_owned(), account_id.to_owned()),
        ("originator".to_owned(), "opi".to_owned()),
        (
            "OpenAI-Beta".to_owned(),
            OPENAI_BETA_RESPONSES_WEBSOCKETS.to_owned(),
        ),
        ("session-id".to_owned(), request_id.to_owned()),
        ("x-client-request-id".to_owned(), request_id.to_owned()),
    ];
    headers.extend(extra_headers.iter().cloned());
    headers
}

fn classify_upgrade_error(error: &WsUpgradeError) -> AttemptFlow {
    match error {
        WsUpgradeError::Transport(cause) => {
            if cause.is_timeout() {
                AttemptFlow::Terminal(ProviderError::Timeout)
            } else {
                AttemptFlow::Fallback("upgrade_transport_error")
            }
        }
        // Authentication and rate-limit statuses stay typed terminal
        // failures; any other non-101 response means the endpoint did not
        // speak WebSocket for this attempt, which is a transport mismatch.
        WsUpgradeError::Status(status) if !matches!(status, 401 | 403 | 429 | 408 | 504) => {
            AttemptFlow::Fallback("upgrade_status")
        }
        WsUpgradeError::Status(status) => AttemptFlow::Terminal(map_http_upgrade_status(*status)),
        // Strict handshake validation failures are protocol problems: they
        // never masquerade as transport loss.
        _ => AttemptFlow::Terminal(ProviderError::StreamError(
            ProviderErrorSummary::attested_static("WebSocket upgrade failed strict validation"),
        )),
    }
}

fn map_http_upgrade_status(status: u16) -> ProviderError {
    match status {
        401 | 403 => ProviderError::CredentialRevoked {
            provider_id: PROVIDER_ID.into(),
        },
        429 => ProviderError::RateLimited {
            retry_after_ms: None,
        },
        408 | 504 => ProviderError::Timeout,
        code => ProviderError::ProviderSide(ProviderErrorSummary::from_http_response(code)),
    }
}

/// Only transport loss can fall back before the first provider event.
/// Frame/PMD validation, allocation and owner-state failures are terminal;
/// resending them over another transport would repeat the logical request.
fn classify_transport_fault(
    fault: &crate::ws::io::Fault,
    received_event: bool,
    mapper: &ResponsesMapper,
) -> AttemptFlow {
    let terminal = |summary: &'static str| {
        AttemptFlow::Terminal(mapper.failure(ProviderError::StreamError(
            ProviderErrorSummary::attested_static(summary),
        )))
    };
    if !matches!(
        fault,
        crate::ws::io::Fault::Io(_)
            | crate::ws::io::Fault::TransportEof
            | crate::ws::io::Fault::Closed
    ) {
        return terminal("OpenAI Codex returned malformed streaming data");
    }
    if received_event {
        AttemptFlow::TransportLost(mapper.failure(ProviderError::StreamError(
            ProviderErrorSummary::attested_static("WebSocket transport failed after stream start"),
        )))
    } else {
        AttemptFlow::Fallback(match fault {
            crate::ws::io::Fault::TransportEof | crate::ws::io::Fault::Closed => "transport_eof",
            _ => "transport_error",
        })
    }
}

/// The transport ended (clean Close, close frame or EOF) without a terminal
/// event: EOF is never success. Before the first provider event this is a transport
/// loss eligible for the bounded SSE fallback; after that event it ends the
/// stream terminally.
fn websocket_closed_before_completion(
    received_event: bool,
    mapper: &ResponsesMapper,
) -> AttemptFlow {
    if received_event {
        AttemptFlow::TransportLost(mapper.failure(ProviderError::StreamError(
            ProviderErrorSummary::attested_static(
                "WebSocket stream closed before response.completed",
            ),
        )))
    } else {
        AttemptFlow::Fallback("transport_eof")
    }
}

/// Compute the delta request body for a reusable continuation, or `None` when
/// the non-input fields changed or the previous full input plus actual
/// response items are not an exact prefix of the new input.
fn delta_body(
    body: &serde_json::Value,
    continuation: &WsContinuation,
) -> Option<serde_json::Value> {
    let without = |value: &serde_json::Value| -> Option<serde_json::Value> {
        let mut stripped = value.clone();
        stripped.as_object_mut()?.remove("input");
        stripped.as_object_mut()?.remove("previous_response_id");
        Some(stripped)
    };
    if without(body)? != without(&continuation.last_full_body)? {
        return None;
    }
    let current = body.get("input")?.as_array()?;
    let mut baseline = continuation.last_input.clone();
    baseline.extend(continuation.last_response_items.iter().cloned());
    if current.len() < baseline.len() || current[..baseline.len()] != baseline[..] {
        return None;
    }
    let mut delta = body.clone();
    delta["previous_response_id"] =
        serde_json::Value::String(continuation.last_response_id.clone());
    delta["input"] = serde_json::Value::Array(current[baseline.len()..].to_vec());
    Some(delta)
}

/// Wire input items for the assistant turn that just completed, excluding
/// tool-call outputs (mirrors the reviewed source's continuation baseline).
fn assistant_response_items(
    message: &AssistantMessage,
    route: &ReplayRoute,
    grammar_input_properties: &std::collections::HashMap<String, String>,
) -> Vec<serde_json::Value> {
    let projected = crate::message::Message::Assistant(message.clone());
    let Ok(replay) = crate::replay::project_replay(
        std::slice::from_ref(&projected),
        route,
        crate::replay::ReplayProjection::NativeOrCollapse,
    ) else {
        return Vec::new();
    };
    crate::api::shared::openai_responses::convert_messages(
        &replay.messages,
        route,
        grammar_input_properties,
        None,
    )
    .into_iter()
    .filter(|item| {
        let item_type = item.get("type").and_then(serde_json::Value::as_str);
        item_type != Some("function_call_output") && item_type != Some("custom_tool_call_output")
    })
    .collect()
}

fn successful_terminal(message: &AssistantMessage) -> bool {
    matches!(
        message.stop_reason,
        crate::stream::StopReason::Stop
            | crate::stream::StopReason::Length
            | crate::stream::StopReason::ToolUse
    )
}

/// The bounded WebSocket attempt loop with the SSE handoff decision.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn drive(
    state: &Arc<WsTransportState>,
    client: &HttpClient,
    transport: TransportPreference,
    session_key: Option<String>,
    base_url: &str,
    account_id: &str,
    bearer: &str,
    full_body: serde_json::Value,
    requested_service_tier: Option<crate::stream::ServiceTier>,
    extra_headers: Vec<(String, String)>,
    wire_facts: Option<ResponsesWireTools>,
    route: ReplayRoute,
    timeout: Option<Duration>,
    connect_timeout: Option<Duration>,
    lease: &GenerationGuard,
    callbacks: RequestCallbacks,
    snapshot: ProducerSnapshot,
    tx: tokio::sync::mpsc::Sender<Result<AssistantStreamEvent, ProviderError>>,
) -> WsLoopOutcome {
    // The generation token carries the cleanup cutoff and the linked caller
    // parent cancellation; every select arm below observes it.
    let cancel = lease.token();
    // Prepared-phase cutoff: a cleanup that fired before this producer
    // started never reaches the wire.
    if cancel.is_cancelled() {
        return WsLoopOutcome::Terminal(ProviderError::Cancelled);
    }
    // Per-session sticky fallback: once recorded, later calls in the same
    // session resolve to SSE without touching WebSocket again.
    if let Some(session) = session_key.as_deref()
        && state.fallback_sessions.contains(session)
    {
        return WsLoopOutcome::Fallback {
            reason: "session_fallback",
            start_emitted: false,
        };
    }

    let mut retried_missing = false;
    let mut retried_limit = false;
    let mut start_emitted = false;
    let reason = loop {
        // Cutoff forbids late retries: a cancelled generation never starts
        // another attempt.
        if cancel.is_cancelled() {
            return WsLoopOutcome::Terminal(ProviderError::Cancelled);
        }
        let outcome = attempt(
            state,
            client,
            transport,
            session_key.as_deref(),
            account_id,
            bearer,
            base_url,
            &full_body,
            requested_service_tier,
            &extra_headers,
            wire_facts.as_ref(),
            &route,
            timeout,
            connect_timeout,
            lease,
            &callbacks,
            &snapshot,
            &tx,
            &mut start_emitted,
        )
        .await;
        match outcome {
            AttemptFlowResult::Done => return WsLoopOutcome::Done,
            AttemptFlowResult::RetryFullInput(_error) if !retried_missing => {
                retried_missing = true;
            }
            AttemptFlowResult::Reconnect if !retried_limit => {
                retried_limit = true;
            }
            AttemptFlowResult::RetryFullInput(error) => {
                return WsLoopOutcome::Terminal(error);
            }
            // Each limit rejection preceded that attempt's first provider
            // event. The existing SSE leg uses the full request.
            AttemptFlowResult::Reconnect => break CONNECTION_LIMIT_CODE,
            AttemptFlowResult::Fallback(reason) => break reason,
            AttemptFlowResult::IdleTimeout(error) => {
                return error.map_or(
                    WsLoopOutcome::Fallback {
                        reason: "idle_timeout",
                        start_emitted,
                    },
                    WsLoopOutcome::Terminal,
                );
            }
            AttemptFlowResult::Terminal(
                error @ (ProviderError::Network(_) | ProviderError::Timeout),
            )
            | AttemptFlowResult::TransportLost(error) => {
                if let Some(session) = session_key.as_deref()
                    && !state.remember_fallback(session, lease)
                {
                    return WsLoopOutcome::Terminal(ProviderError::Cancelled);
                }
                return WsLoopOutcome::Terminal(error);
            }
            AttemptFlowResult::Terminal(error) => return WsLoopOutcome::Terminal(error),
        }
    };
    if let Some(session) = session_key.as_deref()
        && !state.remember_fallback(session, lease)
    {
        return WsLoopOutcome::Terminal(ProviderError::Cancelled);
    }
    WsLoopOutcome::Fallback {
        reason,
        start_emitted,
    }
}

/// Observe input before any new request can own it. Use the normal frame
/// decoder so discarding a complete message preserves the PMD context.
async fn clear_idle_input(
    driver: &mut Driver,
    cancel: &CancellationToken,
    lease: &GenerationGuard,
) -> bool {
    use crate::ws::io::AvailableRead;

    for _ in 0..MAX_IDLE_MESSAGES {
        if cancel.is_cancelled() {
            return false;
        }
        match driver.read_available().await {
            Ok(AvailableRead::Idle) => return true,
            Ok(AvailableRead::Message(message)) => match message.opcode {
                9 => {
                    if driver
                        .queue(10, &message.payload, false, ws::fresh_mask())
                        .is_err()
                        || !matches!(driver.flush().now_or_never(), Some(Ok(())))
                    {
                        return false;
                    }
                }
                8 => {
                    if let Err(fault) = acknowledge_close(driver, &message.payload).await {
                        lease.record_unconfirmed(format!(
                            "peer Close handshake unconfirmed: {fault:?}"
                        ));
                    }
                    return false;
                }
                _ => {}
            },
            Ok(AvailableRead::Incomplete | AvailableRead::Closed) | Err(_) => return false,
        }
    }
    false
}

enum AttemptFlowResult {
    Done,
    RetryFullInput(ProviderError),
    Reconnect,
    Fallback(&'static str),
    IdleTimeout(Option<ProviderError>),
    TransportLost(ProviderError),
    Terminal(ProviderError),
}

/// Acquire or open one WebSocket connection for this call.
#[allow(clippy::too_many_arguments)]
async fn acquire<'a>(
    state: &'a Arc<WsTransportState>,
    client: &HttpClient,
    url: &str,
    headers: &[(String, String)],
    pooled_key: Option<(&str, &str)>,
    cancel: &CancellationToken,
    connect_timeout: Option<Duration>,
    lease: &GenerationGuard,
) -> Result<Acquired<'a>, AttemptFlow> {
    let mut previous = None;
    let reservation = lease
        .with_live(|| {
            pooled_key.and_then(|(session, account)| {
                let key = (session.to_owned(), account.to_owned());
                let mut connections = state.connections.lock().unwrap();
                if connections
                    .slots
                    .get(&key)
                    .is_some_and(|slot| slot.idle.is_none())
                {
                    return None;
                }
                let marker = Arc::new(());
                previous = connections.remove(&key).and_then(|slot| slot.idle);
                connections.slots.insert(
                    key.clone(),
                    PoolSlot {
                        marker: marker.clone(),
                        idle: None,
                        idle_timer: None,
                        release_order: 0,
                    },
                );
                Some(PoolReservation { state, key, marker })
            })
        })
        .ok_or(AttemptFlow::Terminal(ProviderError::Cancelled))?;
    if let Some(mut entry) = previous {
        let eligible = entry.endpoint == url
            && entry.created_at.elapsed() < MAX_CONNECTION_AGE
            && entry.released_at.elapsed() < MAX_IDLE_TIME;
        if eligible && clear_idle_input(&mut entry.driver, cancel, lease).await {
            return Ok(Acquired {
                reservation,
                created_at: Some(entry.created_at),
                driver: entry.driver,
                compression: entry.compression,
                last_response_id: entry.last_response_id,
                continuation: entry.continuation,
            });
        }
        // Recheck idle expiry in case this acquire won the timer race. Also
        // reject aged connections and retire old continuation before reuse.
        if !eligible && let Err(detail) = silent_close(&mut entry.driver).await {
            lease.record_unconfirmed(detail);
        }
    }
    let uri = match url::Url::parse(url) {
        Ok(uri) => uri,
        Err(_) => {
            return Err(AttemptFlow::Terminal(ProviderError::Config(
                ProviderErrorSummary::attested_static("invalid Codex WebSocket URL"),
            )));
        }
    };
    let upgrade = ws::WsUpgradeRequest::new(uri)
        .headers(headers.to_vec())
        .permessage_deflate(ws::PmdOffer {
            client_no_context_takeover: true,
            client_max_window_bits: Some(None),
        });
    let connect = async {
        let budget = connect_timeout.unwrap_or(CONNECT_TIMEOUT);
        if budget.is_zero() {
            ws::upgrade(client, upgrade)
                .await
                .map_err(|error| classify_upgrade_error(&error))
        } else {
            match tokio::time::timeout(budget, ws::upgrade(client, upgrade)).await {
                Ok(result) => result.map_err(|error| classify_upgrade_error(&error)),
                Err(_) => Err(AttemptFlow::Terminal(ProviderError::Timeout)),
            }
        }
    };
    let upgraded = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AttemptFlow::Terminal(ProviderError::Cancelled)),
        result = connect => result?,
    };
    let parameters =
        upgraded
            .negotiation
            .driver_parameters()
            .map(|pmd| crate::ws::io::PmdParameters {
                server_no_context_takeover: pmd.server_no_context_takeover,
                client_no_context_takeover: pmd.client_no_context_takeover,
                server_max_window_bits: pmd.server_max_window_bits,
                client_max_window_bits: pmd.client_max_window_bits.unwrap_or(15),
            });
    let compression = parameters.is_some();
    let driver = crate::ws::io::Driver::new(upgraded.stream, parameters).map_err(|_| {
        AttemptFlow::Terminal(ProviderError::StreamError(
            ProviderErrorSummary::attested_static("WebSocket owner initialization failed"),
        ))
    })?;
    Ok(Acquired {
        reservation,
        compression,
        created_at: Some(tokio::time::Instant::now()),
        driver,
        last_response_id: None,
        continuation: None,
    })
}

/// One full WebSocket attempt: acquire, delta resolution, `response.create`,
/// the shared event mapper, completion, continuation publication and release.
#[allow(clippy::too_many_arguments)]
async fn attempt(
    state: &Arc<WsTransportState>,
    client: &HttpClient,
    transport: TransportPreference,
    session_key: Option<&str>,
    account_id: &str,
    bearer: &str,
    base_url: &str,
    full_body: &serde_json::Value,
    requested_service_tier: Option<crate::stream::ServiceTier>,
    extra_headers: &[(String, String)],
    wire_facts: Option<&ResponsesWireTools>,
    route: &ReplayRoute,
    timeout: Option<Duration>,
    connect_timeout: Option<Duration>,
    lease: &GenerationGuard,
    callbacks: &RequestCallbacks,
    snapshot: &ProducerSnapshot,
    tx: &tokio::sync::mpsc::Sender<Result<AssistantStreamEvent, ProviderError>>,
    start_emitted: &mut bool,
) -> AttemptFlowResult {
    let cancel = lease.token();
    let url = ws_url(base_url);
    let websocket_request_id = session_key
        .map(str::to_owned)
        .unwrap_or_else(|| uuid::Uuid::now_v7().to_string());
    let headers = handshake_headers(bearer, account_id, &websocket_request_id, extra_headers);
    let use_cached_context = matches!(
        transport,
        TransportPreference::WebsocketCached | TransportPreference::Auto
    ) && session_key.is_some();

    lease.set_phase(GenerationPhase::Connecting);
    let mut acquired = match acquire(
        state,
        client,
        &url,
        &headers,
        session_key.map(|session| (session, account_id)),
        &cancel,
        connect_timeout,
        lease,
    )
    .await
    {
        Ok(acquired) => acquired,
        Err(flow) => return flow.into(),
    };
    // The attached WS transport seals generic acquisition. Its own bounded
    // reconnect/full-input/fallback branches retain their separate budgets.
    snapshot.received_response();
    lease.set_phase(if acquired.reservation.is_some() {
        GenerationPhase::Busy
    } else {
        GenerationPhase::Temporary
    });
    let send_body = if use_cached_context {
        acquired
            .continuation
            .as_ref()
            .and_then(|cont| delta_body(full_body, cont))
            .unwrap_or_else(|| full_body.clone())
    } else {
        full_body.clone()
    };
    let mut frame_body = send_body;
    frame_body["type"] = serde_json::Value::String("response.create".into());

    let mut mapper = ResponsesMapper::new(
        PROVIDER_ID,
        crate::model_info::WireApi::OpenAiCodexResponses,
        &route.model,
    )
    .with_requested_service_tier(requested_service_tier);
    if let Some(wire) = wire_facts {
        mapper.set_grammar_tools(wire.grammar_input_properties.clone());
        mapper.set_strict_tools(wire.strict_tools.clone());
        mapper.seed_diagnostics(wire.diagnostics.clone());
    }
    mapper.set_snapshot(snapshot.clone());

    let outcome = run_stream(
        &mut acquired.driver,
        &frame_body,
        acquired.compression,
        acquired.last_response_id.as_deref(),
        &mut mapper,
        timeout,
        &cancel,
        callbacks,
        tx,
        start_emitted,
    )
    .await;
    match outcome {
        Ok((delivered_error, published)) => {
            acquired.driver.bind_logical_cancellation(None);
            let last_response_id = if published && !delivered_error {
                mapper
                    .partial()
                    .response_id
                    .clone()
                    .filter(|id| !id.is_empty())
            } else {
                None
            };
            let final_continuation = if use_cached_context {
                last_response_id.as_ref().map(|response_id| WsContinuation {
                    last_full_body: full_body.clone(),
                    last_input: full_body
                        .get("input")
                        .and_then(serde_json::Value::as_array)
                        .cloned()
                        .unwrap_or_default(),
                    last_response_id: response_id.clone(),
                    last_response_items: assistant_response_items(
                        mapper.partial(),
                        route,
                        wire_facts
                            .map(|wire| &wire.grammar_input_properties)
                            .unwrap_or(&Default::default()),
                    ),
                })
            } else {
                // A plain WebSocket turn can reuse the socket without
                // replacing its cached prefix. Late frames still belong to
                // the most recent response, including uncached turns.
                acquired.continuation
            };
            // Output-delivered errors end that stream: the connection does
            // not return to the pool.
            let mut returning = Some(PooledConnection {
                endpoint: url,
                driver: acquired.driver,
                compression: acquired.compression,
                created_at: acquired
                    .created_at
                    .unwrap_or_else(tokio::time::Instant::now),
                released_at: tokio::time::Instant::now(),
                last_response_id,
                continuation: final_continuation,
            });
            if !delivered_error
                && let Some(reservation) = acquired.reservation.as_ref()
                && let Some(close) = lease
                    .with_live(|| reservation.publish(&mut returning))
                    .flatten()
            {
                state.settle_automatic_close(close).await;
            }
            if let Some(mut temporary) = returning {
                let closed = if delivered_error {
                    close_attempt(&mut temporary.driver)
                        .await
                        .map_err(|fault| format!("rejected Close handshake unconfirmed: {fault:?}"))
                } else {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => silent_close(&mut temporary.driver).await,
                        result = close_temporary(&mut temporary.driver) => result,
                    }
                };
                if let Err(detail) = closed {
                    lease.record_unconfirmed(detail);
                }
            }
            AttemptFlowResult::Done
        }
        Err(mut flow) => {
            // Publish the session route under the cutoff before awaiting Close.
            // Another generation can use SSE while this socket retires.
            if matches!(flow, AttemptFlow::IdleTimeout(_)) {
                let live =
                    session_key.is_none_or(|session| state.remember_fallback(session, lease));
                if let Err(fault) = close_idle(&mut acquired.driver).await {
                    lease
                        .record_unconfirmed(format!("idle Close handshake unconfirmed: {fault:?}"));
                }
                if !live || cancel.is_cancelled() {
                    flow = AttemptFlow::Terminal(mapper.failure(ProviderError::Cancelled));
                }
            } else if matches!(&flow, AttemptFlow::Terminal(error) if is_cancelled(error))
                && let Err(fault) = close_attempt(&mut acquired.driver).await
            {
                lease.record_unconfirmed(format!(
                    "cancelled Close handshake unconfirmed: {fault:?}"
                ));
            } else if matches!(
                flow,
                AttemptFlow::RetryFullInput(_) | AttemptFlow::Reconnect
            ) {
                // A rejected attempt cannot return its socket to the pool.
                // Offer a bounded Close before opening the next connection.
                let _ = close_attempt(&mut acquired.driver).await;
            }
            flow.into()
        }
    }
}

/// Complete the explicit client Close on a temporary connection.
async fn close_temporary(driver: &mut Driver) -> Result<(), String> {
    close_with_budget(driver, CLOSE_BUDGET).await
}

/// Cleanup confirms a peer Close only within this local release budget.
const SILENT_CLOSE_CONFIRM: Duration = Duration::from_millis(250);
const IDLE_CLOSE_PAYLOAD: &[u8] = b"\x03\xe8idle_timeout";

async fn close_idle<S>(driver: &mut crate::ws::io::Driver<S>) -> Result<(), crate::ws::io::Fault>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    close_exchange(driver, IDLE_CLOSE_PAYLOAD, SILENT_CLOSE_CONFIRM).await
}

async fn acknowledge_close(
    driver: &mut Driver,
    payload: &[u8],
) -> Result<(), crate::ws::io::Fault> {
    close_exchange(
        driver,
        &payload[..payload.len().min(2)],
        SILENT_CLOSE_CONFIRM,
    )
    .await
}

async fn close_attempt(driver: &mut Driver) -> Result<(), crate::ws::io::Fault> {
    close_exchange(driver, b"\x03\xe8done", SILENT_CLOSE_CONFIRM).await
}

/// Keep partially written control frames in wire order and discard in-flight
/// receive events within the same deadline as the Close handshake.
async fn close_exchange<S>(
    driver: &mut crate::ws::io::Driver<S>,
    payload: &[u8],
    budget: Duration,
) -> Result<(), crate::ws::io::Fault>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    use crate::ws::io::Fault;
    driver.bind_logical_cancellation(None);
    let deadline = tokio::time::Instant::now() + budget;
    let close = async {
        if !driver.close_started() {
            let queue_close = |driver: &mut crate::ws::io::Driver<S>| {
                driver.queue(8, payload, false, ws::fresh_mask())
            };
            match queue_close(driver) {
                Err(Fault::Busy) => {
                    driver.flush().await?;
                    queue_close(driver)?;
                }
                result => result?,
            }
        }
        loop {
            match driver.finish_close(Some(deadline)).await {
                Err(Fault::CloseReceivePending) => {
                    let _ = driver.next().await?;
                }
                result => return result,
            }
        }
    };
    tokio::time::timeout_at(deadline, close)
        .await
        .map_err(|_| Fault::CloseTimeout)?
}

pub(super) async fn silent_close(driver: &mut Driver) -> Result<(), String> {
    close_with_budget(driver, SILENT_CLOSE_CONFIRM).await
}

/// A single caller deadline covers the Close write, flush, peer response,
/// transport shutdown and EOF. Dropping the borrow leaves state in Driver.
async fn close_with_budget<S>(
    driver: &mut crate::ws::io::Driver<S>,
    budget: Duration,
) -> Result<(), String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    close_exchange(driver, &1000_u16.to_be_bytes(), budget)
        .await
        .map_err(|fault| format!("close handshake unconfirmed: {fault:?}"))
}

fn is_cancelled(error: &ProviderError) -> bool {
    let cause = match error {
        ProviderError::StreamFailure(failure) => failure.cause(),
        cause => cause,
    };
    matches!(cause, ProviderError::Cancelled)
}

async fn wait_for_idle(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

/// Drive the event stream for one attempt. Returns whether a successful
/// completion with a response id was observed (continuation publication is
/// the caller's decision).
#[allow(clippy::too_many_arguments)]
async fn run_stream(
    driver: &mut Driver,
    frame_body: &serde_json::Value,
    compression: bool,
    previous_socket_response_id: Option<&str>,
    mapper: &mut ResponsesMapper,
    timeout: Option<Duration>,
    cancel: &CancellationToken,
    callbacks: &RequestCallbacks,
    tx: &tokio::sync::mpsc::Sender<Result<AssistantStreamEvent, ProviderError>>,
    start_emitted: &mut bool,
) -> Result<(bool, bool), AttemptFlow> {
    driver.bind_logical_cancellation(Some(cancel.clone()));
    let payload = serde_json::to_string(frame_body).unwrap_or_default();
    if let Err(fault) = driver.queue(1, payload.as_bytes(), compression, ws::fresh_mask()) {
        return Err(classify_transport_fault(&fault, false, mapper));
    }
    // Active send cancellation: the cutoff is observed before the request
    // frame leaves the local buffer whenever possible.
    let flushed = tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(crate::ws::io::Fault::Closed),
        result = driver.flush() => result,
    };
    if let Err(fault) = flushed {
        if cancel.is_cancelled() {
            return Err(AttemptFlow::Terminal(
                mapper.failure(ProviderError::Cancelled),
            ));
        }
        return Err(classify_transport_fault(&fault, false, mapper));
    }

    let mut emitted_any = false;
    let mut received_event = false;
    let mut delivered_error = false;
    let timeout = timeout.filter(|budget| !budget.is_zero());
    let next_deadline =
        || timeout.and_then(|budget| tokio::time::Instant::now().checked_add(budget));
    let mut idle_deadline = next_deadline();
    loop {
        if mapper.saw_done {
            return Ok((delivered_error, successful_terminal(mapper.partial())));
        }
        let idle = || {
            AttemptFlow::IdleTimeout(received_event.then(|| {
                mapper.failure(ProviderError::StreamError(
                    ProviderErrorSummary::attested_static(
                        "WebSocket idle timeout after stream start",
                    ),
                ))
            }))
        };
        let message = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                return Err(AttemptFlow::Terminal(
                    mapper.failure(ProviderError::Cancelled),
                ));
            }
            _ = wait_for_idle(idle_deadline) => return Err(idle()),
            message = driver.next() => message,
        };
        let message = match message {
            Ok(message) => message,
            Err(_) if cancel.is_cancelled() => {
                return Err(AttemptFlow::Terminal(
                    mapper.failure(ProviderError::Cancelled),
                ));
            }
            Err(fault) => {
                return Err(classify_transport_fault(&fault, received_event, mapper));
            }
        };
        let Some(message) = message else {
            // Transport ended (clean Close or EOF) without a terminal event:
            // EOF is never success.
            return Err(websocket_closed_before_completion(received_event, mapper));
        };
        match message.opcode {
            8 => {
                let _ = acknowledge_close(driver, &message.payload).await;
                return Err(websocket_closed_before_completion(received_event, mapper));
            }
            9 => {
                if let Err(fault) = driver.queue(10, &message.payload, false, ws::fresh_mask()) {
                    return Err(classify_transport_fault(&fault, received_event, mapper));
                }
                let flushed = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(AttemptFlow::Terminal(mapper.failure(ProviderError::Cancelled))),
                    _ = wait_for_idle(idle_deadline) => return Err(idle()),
                    result = driver.flush() => result,
                };
                if let Err(fault) = flushed {
                    return Err(classify_transport_fault(&fault, received_event, mapper));
                }
                continue;
            }
            10 => continue,
            _ => {}
        }
        let text = if message.opcode == 2 {
            // Binary messages use UTF-8 replacement decoding;
            // text frames have already passed strict UTF-8 validation.
            String::from_utf8_lossy(&message.payload)
        } else {
            match std::str::from_utf8(&message.payload) {
                Ok(text) => std::borrow::Cow::Borrowed(text),
                Err(_) => {
                    return Err(AttemptFlow::Terminal(mapper.failure(
                        ProviderError::StreamError(ProviderErrorSummary::attested_static(
                            "OpenAI Codex returned malformed streaming data",
                        )),
                    )));
                }
            }
        };
        // The published Node client strips one leading BOM per message. Empty
        // messages do not reach the application stream or extend its idle budget.
        let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
        if text.is_empty() {
            continue;
        }
        let value: serde_json::Value = match serde_json::from_str(text) {
            Ok(value) => value,
            Err(_) => {
                // Invalid JSON is a protocol failure: never fallback.
                return Err(AttemptFlow::Terminal(mapper.failure(
                    ProviderError::StreamError(ProviderErrorSummary::attested_static(
                        "OpenAI Codex returned malformed streaming data",
                    )),
                )));
            }
        };
        let kind = value.get("type").and_then(serde_json::Value::as_str);
        // Before a terminal, the mapper gets its ID from response.created.
        // Only the previous ID on this socket establishes that the terminal
        // belongs to a different call.
        if matches!(
            kind,
            Some(
                "response.done" | "response.completed" | "response.incomplete" | "response.failed"
            )
        ) && let Some(previous_id) = previous_socket_response_id
            && mapper
                .partial()
                .response_id
                .as_deref()
                .is_some_and(|current_id| !current_id.is_empty() && current_id != previous_id)
            && value
                .pointer("/response/id")
                .and_then(serde_json::Value::as_str)
                == Some(previous_id)
        {
            continue;
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(AttemptFlow::Terminal(mapper.failure(ProviderError::Cancelled))),
            result = callbacks.notify_raw_async(&value) => {
                if let Err(error) = result { return Err(AttemptFlow::Terminal(mapper.failure(error))); }
            }
        }
        let (code, event) = match kind {
            Some("error") => {
                let (code, summary) = codex_stream_error(
                    PROVIDER_ID,
                    value.get("code"),
                    value.get("message"),
                    value.get("error"),
                );
                let event = ParsedEvent::Valid(ResponsesEvent::Error {
                    raw_stop_reason: None,
                    summary,
                });
                (code, event)
            }
            Some("response.failed") => (
                value
                    .pointer("/response/error/code")
                    .and_then(serde_json::Value::as_str),
                mapper.decode_json(text),
            ),
            _ => (None, mapper.decode_json(text)),
        };
        // Missing-previous recovery precedes public output. Connection-limit
        // recovery has the stricter first-provider-event boundary.
        match (code, event) {
            (
                Some(MISSING_RESPONSE_CODE),
                ParsedEvent::Valid(ResponsesEvent::Error {
                    raw_stop_reason,
                    summary,
                }),
            ) if !emitted_any => {
                return Err(AttemptFlow::RetryFullInput(
                    mapper.stream_failure(raw_stop_reason, summary),
                ));
            }
            (Some(CONNECTION_LIMIT_CODE), ParsedEvent::Valid(ResponsesEvent::Error { .. }))
                if !received_event =>
            {
                return Err(AttemptFlow::Reconnect);
            }
            (_, ParsedEvent::Valid(event)) => {
                let ordinary = kind.is_some_and(|kind| !kind.is_empty())
                    && !matches!(event, ResponsesEvent::Error { .. });
                // WS starts after the first ordinary event passes the raw hook.
                // A retry may replace the mapper without starting the call again.
                let mut start = None;
                if ordinary {
                    received_event = true;
                    if !matches!(event, ResponsesEvent::Created { .. }) {
                        start = mapper.take_start().map(Ok);
                    }
                }
                for item in start.into_iter().chain(mapper.process(event)) {
                    if matches!(item, Ok(AssistantStreamEvent::Start { .. })) {
                        if std::mem::replace(start_emitted, true) {
                            continue;
                        }
                    } else {
                        emitted_any = true;
                    }
                    if item.is_err() {
                        delivered_error = true;
                    }
                    match send_or_cancel(cancel, tx, item).await {
                        Ok(true) => {}
                        Ok(false) => return Ok((delivered_error, false)),
                        Err(error) => {
                            return Err(AttemptFlow::Terminal(mapper.failure(error)));
                        }
                    }
                }
            }
            (_, ParsedEvent::UsageError(error)) => {
                return Err(AttemptFlow::Terminal(mapper.failure(
                    ProviderError::StreamError(ProviderErrorSummary::sanitized(error)),
                )));
            }
            (_, ParsedEvent::Malformed { .. }) => {
                return Err(AttemptFlow::Terminal(mapper.failure(
                    ProviderError::StreamError(ProviderErrorSummary::attested_static(
                        "OpenAI Codex returned malformed streaming data",
                    )),
                )));
            }
        }
        // The next wait starts after callbacks and public delivery. Control
        // frames and discarded previous-response terminals keep this deadline.
        idle_deadline = next_deadline();
    }
}

impl From<AttemptFlow> for AttemptFlowResult {
    fn from(flow: AttemptFlow) -> Self {
        match flow {
            AttemptFlow::RetryFullInput(error) => Self::RetryFullInput(error),
            AttemptFlow::Reconnect => Self::Reconnect,
            AttemptFlow::Fallback(reason) => Self::Fallback(reason),
            AttemptFlow::IdleTimeout(error) => Self::IdleTimeout(error),
            AttemptFlow::TransportLost(error) => Self::TransportLost(error),
            AttemptFlow::Terminal(error) => Self::Terminal(error),
        }
    }
}

#[cfg(test)]
mod close_deadline_tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test(start_paused = true)]
    async fn cleanup_deadline_bounds_a_blocked_close_write_and_flush() {
        let (io, _held_peer) = tokio::io::duplex(1);
        let mut driver = crate::ws::io::Driver::new(io, None).unwrap();
        let started = tokio::time::Instant::now();
        let result = tokio::time::timeout(
            SILENT_CLOSE_CONFIRM * 2,
            close_with_budget(&mut driver, SILENT_CLOSE_CONFIRM),
        )
        .await
        .expect("the cleanup deadline must include writing the Close frame");
        assert!(result.is_err(), "an unresponsive peer cannot confirm Close");
        assert_eq!(started.elapsed(), SILENT_CLOSE_CONFIRM);
    }

    #[tokio::test(start_paused = true)]
    async fn idle_close_confirms_after_an_in_flight_pong() {
        let (io, mut peer) = tokio::io::duplex(128);
        let mut driver = crate::ws::io::Driver::new(io, None).unwrap();
        let exchange = async {
            let mut reply = vec![0x8a, 0, 0x88, IDLE_CLOSE_PAYLOAD.len() as u8];
            reply.extend_from_slice(IDLE_CLOSE_PAYLOAD);
            peer.write_all(&reply).await.unwrap();
            let mut bytes = [0; 6 + IDLE_CLOSE_PAYLOAD.len()];
            peer.read_exact(&mut bytes).await.unwrap();
            assert_eq!(bytes[0], 0x88);
            assert_eq!(bytes[1], 0x80 | IDLE_CLOSE_PAYLOAD.len() as u8);
            for (index, &byte) in IDLE_CLOSE_PAYLOAD.iter().enumerate() {
                assert_eq!(bytes[6 + index] ^ bytes[2 + index % 4], byte);
            }
            peer.shutdown().await.unwrap();
        };
        let ((), result) = tokio::join!(exchange, close_idle(&mut driver));
        result.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn idle_close_deadline_bounds_a_partially_written_pong() {
        let (io, _held_peer) = tokio::io::duplex(1);
        let mut driver = crate::ws::io::Driver::new(io, None).unwrap();
        driver
            .queue(10, b"heartbeat", false, ws::fresh_mask())
            .unwrap();
        let mut flush = Box::pin(driver.flush());
        assert!(futures_util::poll!(&mut flush).is_pending());
        drop(flush);
        let started = tokio::time::Instant::now();
        assert!(matches!(
            close_idle(&mut driver).await,
            Err(crate::ws::io::Fault::CloseTimeout)
        ));
        assert_eq!(started.elapsed(), SILENT_CLOSE_CONFIRM);
    }
}
