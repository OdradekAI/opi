use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use opi_ai::ModelsError;
use opi_ai::message::{
    AssistantContent, AssistantMessage, InputContent, Message, ToolResultMessage, UserMessage,
};
use opi_ai::provider::{ProviderError, Request};
use opi_ai::stream::{StartedChatStream, StopReason};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::diagnostic::code::*;
use crate::diagnostic::{Diagnostic, SOURCE_AGENT, SOURCE_PROVIDER, Severity};
use crate::diagnostic_sink::DiagnosticSink;
use crate::event::{AgentEvent, AgentEventSink, LoopEventSink};
use crate::hooks::{
    AgentHooks, FinishTurnContext, InitialTurnContext, PreparationCommit, PreparationEvidence,
    PrepareNextTurnContext, TurnDecision,
};
use crate::loop_types::{
    AgentError, AgentLoopConfig, AgentLoopContext, AgentRequestOptions, NextTurnState,
};
use crate::message::AgentMessage;

mod preparation;
mod tool_declarations;
mod tools;

use preparation::{abandon_preparation, commit_preparation, settle_preparation_calls};
pub(crate) use tool_declarations::clear_pending_tool_claims;
use tool_declarations::declare_tool_changes;

fn preparation_error(error: ModelsError) -> AgentError {
    if error.is_call_cancelled() {
        AgentError::Cancelled
    } else {
        AgentError::from(error)
    }
}

/// Run the agent loop until completion or cancellation.
///
/// The loop operates on one complete [`NextTurnState`] (context, canonical
/// provider:model selection, inference) owned durably by the Agent.
/// Each turn prepares one logical model call through the registered
/// [`opi_ai::Models`] (route lookup + auth resolution + validation) before
/// the retry loop, then opens every sequential attempt from that same opaque
/// prepared call. `finish_turn` observes the complete state before `TurnEnd`.
/// Only warranted continuation prepares, validates, and atomically applies a
/// next-turn candidate before dispatch.
/// Agent Core imposes no intrinsic turn limit.
///
/// Started model attempts outlive a dropped loop future. Explicit cancellation
/// allows a cooperative adapter to settle its cancellation tail, then joins
/// the attempt's execution before the loop returns. Provider-internal tasks
/// and session resources retain their own cleanup contracts.
///
/// An in-band provider stream `Error` terminal is a provider failure, not a
/// completed turn: the provider's complete terminal message stays visible in
/// the turn's events, no tool call is launched, and the run fails with a
/// typed, non-retryable provider error.
///
/// When `context.evidence_sink` is `Some`, the loop emits ordered, redacted
/// evidence records (provider/tool/retry) over stable run/turn/call identities.
/// An emission failure advances the run's versioned evidence
/// health (fail-open for the run; the authorizer then fails closed under a
/// complete-evidence policy). Evidence setup and run finalization are the
/// caller's responsibility.
pub async fn agent_loop(
    context: AgentLoopContext,
    config: AgentLoopConfig,
    hooks: &dyn AgentHooks,
    events: AgentEventSink,
    cancel: CancellationToken,
) -> AgentLoopResult {
    let events = LoopEventSink::observer(events);
    run_operation(
        context,
        config,
        &AgentRequestOptions::default(),
        hooks,
        events,
        cancel,
        LoopOperation::Run,
    )
    .await
}

/// Complete core-owned result of one low-level loop execution.
///
/// The actual state, terminal outcome, and final evidence health remain
/// composable even when execution fails. Discarding this value would also
/// discard evidence-health and uncertain-side-effect truth.
///
/// ```compile_fail
/// #![deny(unused_must_use)]
/// use opi_agent::AgentLoopResult;
/// fn result() -> AgentLoopResult { unimplemented!() }
/// fn discard() { result(); }
/// ```
#[must_use = "inspect execution outcome and evidence health before discarding a loop result"]
pub struct AgentLoopResult {
    pub(crate) state: NextTurnState,
    pub(crate) committed_state: Option<NextTurnState>,
    pub(crate) pending_deferred: Option<opi_ai::types::deferred::DeferredHandle>,
    pub(crate) identities: crate::evidence::IdentityAllocator,
    pub(crate) evidence_health: crate::evidence::EvidenceHealth,
    pub(crate) terminal_outcome: crate::evidence::TerminalOutcome,
    pub(crate) error: Option<AgentError>,
}

impl std::fmt::Debug for AgentLoopResult {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AgentLoopResult")
            .field("state", &self.state)
            .field("pending_deferred", &self.pending_deferred)
            .field("error", &self.error)
            .field("terminal_outcome", &self.terminal_outcome)
            .field("evidence_health", &self.evidence_health)
            .finish_non_exhaustive()
    }
}

impl AgentLoopResult {
    /// State retained at the loop boundary, including any actual terminal tool
    /// result produced before a partial-side-effect or cleanup-unknown error.
    pub fn state(&self) -> &NextTurnState {
        &self.state
    }

    /// Most recent externally committed preparation, if one settled successfully.
    /// Undelivered selected queue input is excluded from this rollback baseline.
    pub fn committed_state(&self) -> Option<&NextTurnState> {
        self.committed_state.as_ref()
    }

    /// Handle retained when the provider submitted an asynchronous response.
    ///
    /// A pending Deferred terminal is a successful, resumable turn. The
    /// caller owns the next explicit fetch or cancel operation; the loop never
    /// polls or cancels it implicitly.
    pub fn pending_deferred(&self) -> Option<&opi_ai::types::deferred::DeferredHandle> {
        self.pending_deferred.as_ref()
    }

    /// The owning execution error, if the loop did not complete normally.
    pub fn error(&self) -> Option<&AgentError> {
        self.error.as_ref()
    }

    /// Exact terminal execution outcome.
    pub fn terminal_outcome(&self) -> &crate::evidence::TerminalOutcome {
        &self.terminal_outcome
    }

    /// Final core-owned evidence-health snapshot.
    pub fn evidence_health(&self) -> &crate::evidence::EvidenceHealth {
        &self.evidence_health
    }

    /// Consume the lifecycle result into the traditional execution result.
    pub fn into_execution_result(self) -> Result<NextTurnState, AgentError> {
        match self.error {
            Some(error) => Err(error),
            None => Ok(self.state),
        }
    }
}

pub(crate) fn terminal_outcome_for_error(error: &AgentError) -> crate::evidence::TerminalOutcome {
    match error {
        AgentError::Cancelled | AgentError::Tool(crate::tool::ToolError::Cancelled) => {
            crate::evidence::TerminalOutcome::Cancelled
        }
        AgentError::Tool(crate::tool::ToolError::PartialSideEffect(_)) => {
            crate::evidence::TerminalOutcome::PartialSideEffect
        }
        AgentError::Tool(crate::tool::ToolError::CleanupUnknown(_)) => {
            crate::evidence::TerminalOutcome::CleanupUnknown
        }
        AgentError::Provider(_)
        | AgentError::InvalidArmedRun
        | AgentError::InvalidContinuation(_)
        | AgentError::InvalidModelSpec { .. }
        | AgentError::UnknownProvider { .. }
        | AgentError::UnknownModel { .. }
        | AgentError::AuthFailed(_)
        | AgentError::CredentialNeeded { .. }
        | AgentError::CredentialRevoked { .. }
        | AgentError::AccountIdMissing { .. }
        | AgentError::Hook(_)
        | AgentError::Tool(crate::tool::ToolError::ExecutionFailed(_))
        | AgentError::MaxTurnsExceeded(_)
        | AgentError::EvidenceSetup(_)
        | AgentError::EvidenceFinalization(_)
        | AgentError::SessionResume(_)
        | AgentError::SessionPersist(_)
        | AgentError::RouteNotDispatchable { .. }
        | AgentError::RequestRouteMismatch { .. }
        | AgentError::CredentialTerminated { .. }
        | AgentError::AttemptAlreadyActive
        | AgentError::RetryNotReady { .. }
        | AgentError::CallSealed { .. }
        | AgentError::ProviderProtocol { .. }
        | AgentError::InvalidNextTurnCandidate(_)
        | AgentError::InvalidToolRegistration(_) => crate::evidence::TerminalOutcome::Failed,
    }
}

pub(crate) enum LoopOperation {
    Run,
    /// The stateful wrapper has appended this many pending prompt messages.
    Prompt {
        appended: usize,
    },
    ContinueAfterAssistant,
    Prepare,
}

/// Run the loop and retain its identity allocator for post-loop finalization.
pub(crate) async fn run_operation(
    context: AgentLoopContext,
    config: AgentLoopConfig,
    options: &AgentRequestOptions,
    hooks: &dyn AgentHooks,
    events: LoopEventSink,
    cancel: CancellationToken,
    operation: LoopOperation,
) -> AgentLoopResult {
    let preparation_only = matches!(operation, LoopOperation::Prepare);
    // Clone the sink/collector/collection handles up front (before any partial
    // move out of `context`) so every failure path below can record an
    // observation and prepare the next route. `None` means emission is disabled
    // and nothing below observes any behavior change.
    let diagnostic_sink = context.diagnostic_sink.clone();
    let collection = context.collection.clone();
    let registry = context.registry.clone();
    let authorizer = context.authorizer.clone();
    let mut evidence_health = context.evidence_health;
    let evidence_sink = context.evidence_sink.clone();
    let invocation_context =
        crate::authority::InvocationContext::from_session_id(context.session_id.as_deref());
    // One identity allocator per run mints opaque, non-reused run/turn/call
    // identities and a monotonic run-local sequence. Identities are minted
    // immediately before the corresponding lifecycle evidence is emitted, so
    // correlation precedes any external effect.
    let mut identities = crate::evidence::IdentityAllocator::new();
    let run = identities.run_id();
    let mut state = context.state;
    let mut committed_state = None;
    let mut pending_deferred = None;
    let mut pending_preparation = Vec::new();
    let mut preparation_calls = Vec::new();
    let mut preparation_uncertainty = None;

    macro_rules! finish_with_error {
        ($error:expr) => {{
            let error = $error;
            abandon_preparation(
                &evidence_sink,
                &mut identities,
                &mut evidence_health,
                &mut pending_preparation,
                if matches!(&error, AgentError::Cancelled) {
                    crate::evidence::CompactionOutcome::Aborted
                } else {
                    crate::evidence::CompactionOutcome::Failed
                },
            );
            if matches!(&error, AgentError::MaxTurnsExceeded(_)) {
                observe(&diagnostic_sink, Diagnostic::from(&error));
            }
            if matches!(&error, AgentError::Cancelled) {
                let diagnostic_call = identities.next_call();
                emit_evidence(
                    &evidence_sink,
                    &mut identities,
                    &mut evidence_health,
                    run,
                    None,
                    diagnostic_call,
                    None,
                    crate::evidence::CallKind::Diagnostic,
                    crate::evidence::EvidencePayload::Diagnostic(
                        crate::evidence::RedactedDiagnostic {
                            severity: Severity::Info,
                            code: CODE_AGENT_CANCELLED,
                        },
                    ),
                );
            }
            events.finish(&state.context).await;
            return AgentLoopResult {
                state,
                committed_state,
                pending_deferred,
                identities,
                evidence_health,
                terminal_outcome: preparation_uncertainty
                    .unwrap_or_else(|| terminal_outcome_for_error(&error)),
                error: Some(error),
            };
        }};
    }

    macro_rules! finish_success {
        () => {{
            if !pending_preparation.is_empty() || preparation_uncertainty.is_some() {
                finish_with_error!(AgentError::Hook(
                    "preparation has no confirmed terminal outcome".to_owned(),
                ));
            }
            events.finish(&state.context).await;
            return AgentLoopResult {
                state,
                committed_state,
                pending_deferred,
                identities,
                evidence_health,
                terminal_outcome: crate::evidence::TerminalOutcome::Success,
                error: None,
            };
        }};
    }

    events.emit(AgentEvent::AgentStart).await;

    let mut completed_turns = 0_u64;
    let mut pending_steering = Vec::new();
    let mut pending_follow_up = Vec::new();
    let tool_defs = registry.definitions();
    loop {
        let turn = identities.next_turn();
        if cancel.is_cancelled() {
            restore_queue(&context.steering_queue, pending_steering);
            restore_queue(&context.follow_up_queue, pending_follow_up);
            observe(&diagnostic_sink, cancelled_diagnostic("before_turn"));
            finish_with_error!(AgentError::Cancelled);
        }
        if completed_turns == 0 && matches!(operation, LoopOperation::ContinueAfterAssistant) {
            pending_steering = drain_queue(&context.steering_queue);
            if pending_steering.is_empty() {
                pending_follow_up = pop_follow_up(&context.follow_up_queue);
            }
        }

        if !preparation_only {
            events.emit(AgentEvent::TurnStart).await;
        }
        if completed_turns == 0
            && let LoopOperation::Prompt { appended } = operation
        {
            let mut prompts = state.context.split_off(state.context.len() - appended);
            declare_tool_changes(&state.context, &mut prompts, &tool_defs);
            for message in prompts {
                events.emit_message(message.clone()).await;
                state.context.push(message);
            }
        }
        // First-request steering can be queued by prompt and declaration
        // listeners. Assistant-tail continuation keeps its preselected input.
        if completed_turns == 0
            && matches!(operation, LoopOperation::Run | LoopOperation::Prompt { .. })
        {
            pending_steering = drain_queue(&context.steering_queue);
        }

        let mut input_context_start = state.context.len();
        macro_rules! fail_before_dispatch {
            ($error:expr) => {{
                // Selected input is only delivered once an attempt starts.
                // Keep both low-level state and the queues retryable on an
                // earlier transform, conversion, preparation, or cancel error.
                if !pending_steering.is_empty() || !pending_follow_up.is_empty() {
                    state.context.truncate(input_context_start);
                    restore_queue(
                        &context.steering_queue,
                        std::mem::take(&mut pending_steering),
                    );
                    restore_queue(
                        &context.follow_up_queue,
                        std::mem::take(&mut pending_follow_up),
                    );
                }
                finish_with_error!($error);
            }};
        }

        state.context.extend(
            pending_steering
                .iter()
                .chain(&pending_follow_up)
                .cloned()
                .map(user_text_message),
        );

        if completed_turns == 0 {
            let preparation_health_generation = evidence_health.generation();
            let mut externally_committed = false;
            let selected_input = state.context[input_context_start..].to_vec();
            let initial_ctx = InitialTurnContext {
                state: state.clone(),
            };
            let prepared = {
                let evidence = PreparationEvidence {
                    provider_calls: &mut preparation_calls,
                    events: &events,
                    sink: &evidence_sink,
                    identities: &mut identities,
                    health: &mut evidence_health,
                    turn,
                    pending: &mut pending_preparation,
                    uncertain_outcome: &mut preparation_uncertainty,
                };
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => Err(AgentError::Cancelled),
                    candidate = hooks.prepare_initial_turn(initial_ctx, cancel.clone(), evidence) => candidate,
                }
            };
            let prepared = match prepared {
                Ok(candidate) => {
                    commit_preparation(
                        hooks,
                        &collection,
                        candidate,
                        &selected_input,
                        cancel.clone(),
                        PreparationEvidence {
                            provider_calls: &mut preparation_calls,
                            events: &events,
                            sink: &evidence_sink,
                            identities: &mut identities,
                            health: &mut evidence_health,
                            turn,
                            pending: &mut pending_preparation,
                            uncertain_outcome: &mut preparation_uncertainty,
                        },
                    )
                    .await
                }
                Err(error) => Err(error),
            };
            settle_preparation_calls(&mut preparation_calls, &cancel).await;
            match prepared {
                Ok(Some((candidate, commit))) => {
                    input_context_start = candidate.context.len() - selected_input.len();
                    if commit == PreparationCommit::ExternalStateCommitted {
                        externally_committed = true;
                        let mut baseline = candidate.clone();
                        baseline.context.truncate(input_context_start);
                        committed_state = Some(baseline);
                    }
                    // Commit settlement is authoritative even when cancellation
                    // arrived while external persistence was in progress.
                    state = candidate;
                }
                Ok(None) => {}
                Err(error) => fail_before_dispatch!(error),
            }
            if !pending_preparation.is_empty() {
                fail_before_dispatch!(AgentError::Hook(
                    "preparation did not settle its compaction".to_owned(),
                ));
            }
            if preparation_uncertainty.is_some() {
                fail_before_dispatch!(AgentError::Hook(
                    "preparation left an uncertain external effect".to_owned(),
                ));
            }
            if !evidence_health.is_healthy()
                && (externally_committed
                    || evidence_health.generation() != preparation_health_generation)
            {
                fail_before_dispatch!(AgentError::EvidenceFinalization(
                    "preparation evidence is incomplete; next dispatch withheld".to_owned(),
                ));
            }
            if cancel.is_cancelled() {
                fail_before_dispatch!(AgentError::Cancelled);
            }
        }

        if preparation_only {
            finish_success!();
        }

        // Preparation may replace the transcript. Reconcile against the
        // accepted history before delivering the selected queue input.
        let mut pending = state.context.split_off(input_context_start);
        if !pending.is_empty() {
            events
                .emit(AgentEvent::QueueUpdate {
                    steering: pending_steering.clone(),
                    follow_up: pending_follow_up.clone(),
                })
                .await;
        }
        declare_tool_changes(&state.context, &mut pending, &tool_defs);
        for message in pending {
            events.emit_message(message.clone()).await;
            state.context.push(message);
        }

        let transformed = match hooks
            .transform_context(state.context.clone(), cancel.clone())
            .await
        {
            Ok(transformed) => transformed,
            Err(error) => {
                fail_before_dispatch!(error);
            }
        };

        let llm_messages = match hooks.convert_to_llm(&transformed) {
            Ok(messages) => messages,
            Err(error) => {
                fail_before_dispatch!(error);
            }
        };

        let mut has_tools_pending = false;
        // Product retry display counter: the 1-based index of the last retry
        // the SDK acquisition owner admitted for this logical call. The SDK
        // owns classification, counters, backoff and sealing; this loop only
        // schedules the admitted attempts and keeps the product events.
        let mut retry_admitted: u32 = 0;
        let product_max_attempts = config.retry.as_ref().map(|r| r.max_attempts).unwrap_or(0);

        // Build the request ONCE per turn from the applied state's inference +
        // canonical model selection. Retries reuse the same prepared call, so
        // the request is not rebuilt inside the retry loop.
        let context_input = opi_ai::transcript::Context {
            system_prompt: context.system.clone(),
            messages: llm_messages,
            tools: Vec::new(),
        };
        if cancel.is_cancelled() {
            fail_before_dispatch!(AgentError::Cancelled);
        }
        // Schema admission can be CPU-bound. Cancellation discards this owned
        // job's result; it does not claim to synchronously stop the compiler.
        let normalization = tokio::task::spawn_blocking(move || {
            opi_ai::transcript::normalize_context(context_input)
        });
        let normalized = tokio::select! {
            biased;
            _ = cancel.cancelled() => { fail_before_dispatch!(AgentError::Cancelled); }
            result = normalization => match result {
                Ok(result) => result,
                Err(_) => { fail_before_dispatch!(AgentError::Hook("context normalization worker failed".into())); }
            },
        };
        let normalized_context = match normalized {
            Ok(context) => context,
            Err(error) => fail_before_dispatch!(AgentError::from(ProviderError::from(error))),
        };
        let request = Request {
            projection: options.projection,
            transport: options.transport,
            model: state.model_selection.to_spec(),
            context: normalized_context,
            max_tokens: state.inference.max_tokens,
            temperature: state.inference.temperature,
            sampling_params: options.sampling_params.clone(),
            thinking: state.inference.thinking.clone(),
            stop_sequences: options.stop_sequences.clone(),
            metadata: options.metadata.clone(),
            cancel: cancel.clone(),
            timeout: options.timeout,
            extra_headers: options.extra_headers.clone(),
            cache_retention: options.cache_retention,
            session_id: context.session_id.clone(),
            telemetry_context: None,
            callbacks: options.callbacks.clone(),
        };

        // Prepare one logical model call: route lookup, capability/wire
        // validation, and auth resolution all happen here, once, before any
        // model-request dispatch. A failure returns a typed error without
        // selecting another provider, model, wire, or credential policy.
        // The product caps extra sends. The SDK keeps the provider's
        // acquisition rules and computes the wait for each admitted send.
        let preparation = if let Some(api) = &options.deferred_api {
            collection.prepare_deferred_submit(api, request).await
        } else {
            collection
                .prepare_simple_call_with_retry_limits(
                    &state.model_selection.to_spec(),
                    request,
                    Default::default(),
                    product_max_attempts,
                    options.max_retry_delay_ms,
                )
                .await
        };
        let prepared = match preparation {
            Ok(prepared) => prepared,
            Err(e) => {
                let err = preparation_error(e);
                if matches!(&err, AgentError::Cancelled) {
                    observe(&diagnostic_sink, cancelled_diagnostic("during_prepare"));
                    fail_before_dispatch!(err);
                }
                let diagnostic: Diagnostic = (&err).into();
                let diagnostic_call = identities.next_call();
                emit_evidence(
                    &evidence_sink,
                    &mut identities,
                    &mut evidence_health,
                    run,
                    Some(turn),
                    diagnostic_call,
                    None,
                    crate::evidence::CallKind::Diagnostic,
                    crate::evidence::EvidencePayload::Diagnostic(
                        crate::evidence::RedactedDiagnostic {
                            severity: diagnostic.severity,
                            code: diagnostic.code,
                        },
                    ),
                );
                observe_provider_failure(&diagnostic_sink, diagnostic);
                fail_before_dispatch!(err);
            }
        };

        // The prepared call resolves the one immutable provider route reused
        // across retries. Allocate its call identity and emit a Provider record
        // carrying the requested/resolved route facts. The actual route is
        // provider-reported and only known after
        // the response; the pre-dispatch record marks it unknown rather than
        // copying `resolved`, so a real divergence (if the provider ever reports
        // a different model/wire) is not silently normalized away.
        let resolved_route = prepared.route();
        let provider_call = identities.next_call();
        let mut provider_evidence = match crate::evidence::ProviderEvidenceFacts::from_prepared(
            &state.model_selection.to_spec(),
            resolved_route,
            prepared.auth_provenance(),
        ) {
            Ok(facts) => {
                emit_evidence(
                    &evidence_sink,
                    &mut identities,
                    &mut evidence_health,
                    run,
                    Some(turn),
                    provider_call,
                    None,
                    crate::evidence::CallKind::Provider,
                    crate::evidence::EvidencePayload::Provider(facts.clone()),
                );
                Some(facts)
            }
            Err(_) if evidence_sink.is_some() => {
                // A malformed fact must not be normalized into configured or
                // default provenance. Mark capture incomplete before dispatch;
                // complete-evidence policy will reject later side effects.
                evidence_health.advance_on_failure(crate::evidence::EvidenceFailureCode::Emission);
                None
            }
            Err(_) => None,
        };

        // Outcome of the turn's provider/tool work, collected inside the stream
        // loop and consumed by the completed-turn stop and continuation gates.
        let mut turn_tool_results: Vec<ToolResultMessage> = Vec::new();
        let mut turn_terminate = false;
        let completed_message;

        'stream: loop {
            // The execution owns the attempt independently of this consumer.
            // Terminal absorption and typed partial failures remain shared
            // with ChatStream; explicit caller cancellation joins the owner.
            let mut stream = match prepared.start_attempt_with_telemetry() {
                Ok(attempt) => attempt.start(),
                Err(ModelsError::CallCancelled) => {
                    observe(&diagnostic_sink, cancelled_diagnostic("during_prepare"));
                    fail_before_dispatch!(AgentError::Cancelled);
                }
                Err(e) => {
                    let err = AgentError::from(e);
                    let diagnostic = Diagnostic::from(&err);
                    observe_provider_failure(&diagnostic_sink, diagnostic);
                    fail_before_dispatch!(err);
                }
            };
            pending_steering.clear();
            pending_follow_up.clear();
            let mut display = AssistantDisplay::default();

            while let Some(item) = {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        let mut partial = cancel_turn_stream(&mut stream, &mut display, &events).await;
                        pending_deferred = partial.deferred.as_deref().cloned();
                        partial.stop_reason = StopReason::Aborted;
                        partial.error_message = Some("Request aborted by user".to_owned());
                        let agent_msg = AgentMessage::Llm(Message::Assistant(partial));
                        emit_assistant_end(&events, &agent_msg, display.started).await;
                        // Give the finish hook the observed turn while keeping
                        // the aborted assistant out of the replayable context.
                        let mut observed_state = state.clone();
                        observed_state.context.push(agent_msg.clone());
                        let _ = finish_turn(hooks, &events, &observed_state, &agent_msg, &[], &cancel).await;
                        observe(
                            &diagnostic_sink,
                            cancelled_diagnostic("during_stream"),
                        );
                        finish_with_error!(AgentError::Cancelled);
                    }
                    item = stream.next() => item,
                }
            } {
                match item {
                    Ok(event) => {
                        display.observe(&event);
                        // Any successfully delivered stream item is the
                        // streaming-response handoff; the SDK acquisition
                        // owner seals retry from here (observed through its
                        // admission and sealed state below).
                        let terminal = process_stream_event(&event, &events).await;
                        if let Some(msg) = terminal.into_message() {
                            // Use the provider's complete terminal payload, which can
                            // include thinking, rather than reassembling it from the
                            // streamed deltas.
                            let agent_msg = AgentMessage::Llm(Message::Assistant(msg));

                            emit_assistant_end(&events, &agent_msg, display.started).await;

                            state.context.push(agent_msg.clone());

                            if let (
                                Some(provider_evidence),
                                AgentMessage::Llm(Message::Assistant(assistant)),
                            ) = (provider_evidence.take(), &agent_msg)
                            {
                                let actual_model = assistant
                                    .response_model
                                    .as_deref()
                                    .unwrap_or(&assistant.model);
                                let actual =
                                    crate::evidence::ActualRoute::from_reported_provider_model(
                                        assistant.provider.clone(),
                                        actual_model.to_owned(),
                                        crate::evidence::UnknownReason::NotReported,
                                    );
                                match actual {
                                    Ok(actual) => {
                                        emit_evidence(
                                            &evidence_sink,
                                            &mut identities,
                                            &mut evidence_health,
                                            run,
                                            Some(turn),
                                            provider_call,
                                            None,
                                            crate::evidence::CallKind::Provider,
                                            crate::evidence::EvidencePayload::Provider(
                                                provider_evidence.with_actual(actual),
                                            ),
                                        );
                                    }
                                    Err(_) if evidence_sink.is_some() => evidence_health
                                        .advance_on_failure(
                                            crate::evidence::EvidenceFailureCode::Emission,
                                        ),
                                    Err(_) => {}
                                }
                            }

                            // Deferred submission is a successful terminal with
                            // caller-owned follow-up work. Retain the handle and
                            // end this invocation before tool dispatch, queue
                            // polling, or hook-driven continuation can treat the
                            // placeholder as an ordinary completed answer.
                            if let AgentMessage::Llm(Message::Assistant(assistant)) = &agent_msg
                                && assistant.stop_reason == opi_ai::stream::StopReason::Deferred
                            {
                                let Some(handle) = assistant.deferred.as_deref().cloned() else {
                                    finish_with_error!(AgentError::ProviderProtocol {
                                        detail: opi_ai::provider::ProviderErrorSummary::sanitized(
                                            "deferred terminal did not carry a handle",
                                        ),
                                    });
                                };
                                pending_deferred = Some(handle);
                                if let Err(error) =
                                    finish_turn(hooks, &events, &state, &agent_msg, &[], &cancel)
                                        .await
                                {
                                    finish_with_error!(error);
                                }
                                finish_success!();
                            }

                            let content = match &agent_msg {
                                AgentMessage::Llm(Message::Assistant(a)) => &a.content,
                                _ => &Vec::new(),
                            };
                            let tool_calls: Vec<_> = content
                                .iter()
                                .filter_map(|c| match c {
                                    AssistantContent::ToolCall { tool_call } => {
                                        Some(tool_call.clone())
                                    }
                                    _ => None,
                                })
                                .collect();

                            if !tool_calls.is_empty() {
                                has_tools_pending = true;
                                let output_truncated = matches!(
                                    &agent_msg,
                                    AgentMessage::Llm(Message::Assistant(message))
                                        if message.stop_reason == opi_ai::stream::StopReason::Length
                                );
                                let tools::CompletedToolBatch {
                                    tool_results,
                                    all_terminate,
                                    terminal_error: tool_terminal_error,
                                } = match tools::run_tool_batch(
                                    tool_calls,
                                    output_truncated,
                                    tools::ToolBatchContext {
                                        events: &events,
                                        evidence_sink: &evidence_sink,
                                        identities: &mut identities,
                                        registry: &registry,
                                        authorizer: authorizer.as_ref(),
                                        evidence_health: &mut evidence_health,
                                        run,
                                        turn,
                                        provider_call,
                                        invocation_context: &invocation_context,
                                        context: &mut state.context,
                                        hooks,
                                        cancel: &cancel,
                                        diagnostic_sink: &diagnostic_sink,
                                    },
                                )
                                .await
                                {
                                    Ok(completed) => completed,
                                    Err(error) => finish_with_error!(error),
                                };

                                if let Some(error) = tool_terminal_error {
                                    let _ = finish_turn(
                                        hooks,
                                        &events,
                                        &state,
                                        &agent_msg,
                                        &tool_results,
                                        &cancel,
                                    )
                                    .await;
                                    finish_with_error!(error);
                                }

                                turn_tool_results = tool_results;
                                turn_terminate = all_terminate;
                            }

                            completed_message = agent_msg;
                            break 'stream;
                        }
                    }
                    Err(failure) => {
                        // Task 20.4: the SDK acquisition owner classifies the
                        // observed failure, keeps the per-variant send
                        // counters, computes the source-qualified wait and
                        // seals post-handoff/unknown-dispatch states. This
                        // loop only schedules the admitted attempts.
                        let cause = failure.cause().clone();
                        pending_deferred = failure.message().deferred.as_deref().cloned();
                        if let Some(admission) = prepared
                            .retry_admission()
                            .filter(|_| pending_deferred.is_none())
                        {
                            retry_admitted = admission.retry_index;
                            let delay_ms = admission.delay_ms;

                            events
                                .emit(AgentEvent::AutoRetryStart {
                                    attempt: retry_admitted,
                                    max_attempts: prepared.max_retries(),
                                    delay_ms,
                                    error_message: cause.to_string(),
                                })
                                .await;
                            observe(
                                &diagnostic_sink,
                                Diagnostic::new(
                                    Severity::Warning,
                                    CODE_PROVIDER_RETRY_ATTEMPT,
                                    SOURCE_PROVIDER,
                                    "retrying after retryable provider error",
                                )
                                .details(json!({
                                    "attempt": retry_admitted,
                                    "max_attempts": prepared.max_retries(),
                                    "delay_ms": delay_ms,
                                })),
                            );

                            // Cancellable wait on the SDK-computed delay; the
                            // acquisition owner enforces readiness at the
                            // next start_attempt.
                            tokio::select! {
                                biased;
                                _ = cancel.cancelled() => {
                                    observe(
                                        &diagnostic_sink,
                                        cancelled_diagnostic("during_retry_sleep"),
                                    );
                                    finish_with_error!(AgentError::Cancelled);
                                }
                                _ = tokio::time::sleep(
                                    std::time::Duration::from_millis(delay_ms)
                                ) => {}
                            }
                            // Re-open the next attempt from the SAME prepared
                            // call: route and auth are not re-resolved. Emit a
                            // Retry record parented to the provider call: the
                            // attempt re-opens the one immutable route (no
                            // re-resolution), so it is a child of the provider
                            // call.
                            let retry_call = identities.next_call();
                            emit_evidence(
                                &evidence_sink,
                                &mut identities,
                                &mut evidence_health,
                                run,
                                Some(turn),
                                retry_call,
                                Some(provider_call),
                                crate::evidence::CallKind::Retry,
                                crate::evidence::EvidencePayload::Structured(
                                    crate::evidence::RedactedValue::redacted(
                                        json!({ "attempt": retry_admitted }),
                                        crate::diagnostic::RedactionMode::Summary,
                                    ),
                                ),
                            );
                            continue 'stream;
                        }

                        // Start the one admitted strict downgrade from the
                        // same prepared call. Its adapter runs the payload
                        // callback and handles any pre-send token wait. The
                        // rebuilt message carries the downgrade diagnostic.
                        if let Some(strict_variant) = prepared
                            .strict_variant_admission()
                            .filter(|_| pending_deferred.is_none())
                        {
                            observe(
                                &diagnostic_sink,
                                Diagnostic::new(
                                    Severity::Warning,
                                    CODE_PROVIDER_STRICT_DOWNGRADE,
                                    SOURCE_PROVIDER,
                                    "rebuilding one strict-tool downgrade variant",
                                )
                                .details(json!({ "reason": strict_variant.reason })),
                            );
                            continue 'stream;
                        }

                        if retry_admitted > 0 {
                            // The SDK sealed the episode: a post-handoff
                            // failure suppressed the remaining budget, or the
                            // budget is spent.
                            let retry_suppressed_after_partial_output = prepared.acquisition_seal()
                                == Some(opi_ai::retry::AcquisitionSeal::PostHandoff)
                                && cause.is_retryable();

                            events
                                .emit(AgentEvent::AutoRetryEnd {
                                    success: false,
                                    attempt: retry_admitted,
                                    final_error: Some(cause.to_string()),
                                })
                                .await;
                            if retry_suppressed_after_partial_output {
                                observe(
                                    &diagnostic_sink,
                                    Diagnostic::new(
                                        Severity::Warning,
                                        CODE_PROVIDER_RETRY_SUPPRESSED_AFTER_PARTIAL_OUTPUT,
                                        SOURCE_PROVIDER,
                                        "retry suppressed after partial provider output",
                                    )
                                    .details(json!({
                                        "attempts": retry_admitted,
                                        "max_attempts": prepared.max_retries(),
                                    })),
                                );
                            } else {
                                observe(
                                    &diagnostic_sink,
                                    Diagnostic::new(
                                        Severity::Error,
                                        CODE_PROVIDER_RETRY_EXHAUSTED,
                                        SOURCE_PROVIDER,
                                        "provider retries exhausted",
                                    )
                                    .details(json!({
                                        "attempts": retry_admitted,
                                        "max_attempts": prepared.max_retries(),
                                    }))
                                    .action("reduce request frequency or check model availability"),
                                );
                            }
                        }

                        // Failure partial preservation (AIR-047/P20-S02): when
                        // the failed call generated observable content or
                        // diagnostics, the canonical partial stays visible in
                        // the turn's events and Agent state, exactly like the
                        // pre-cutover in-band error terminal. A setup failure
                        // (no generated content, unknown usage) emits no
                        // message, matching contentless transport failures.
                        let failure_message = failure.message().clone();
                        let has_payload = !failure_message.content.is_empty()
                            || failure_message.error_message.is_some();
                        if has_payload {
                            let agent_msg = AgentMessage::Llm(Message::Assistant(failure_message));

                            emit_assistant_end(&events, &agent_msg, display.started).await;

                            state.context.push(agent_msg.clone());

                            if let (
                                Some(provider_evidence),
                                AgentMessage::Llm(Message::Assistant(assistant)),
                            ) = (provider_evidence.take(), &agent_msg)
                            {
                                let actual = if failure.requested_route_only() {
                                    Ok(crate::evidence::ActualRoute::unknown(
                                        crate::evidence::UnknownReason::NotReported,
                                    ))
                                } else {
                                    let actual_model = assistant
                                        .response_model
                                        .as_deref()
                                        .unwrap_or(&assistant.model);
                                    crate::evidence::ActualRoute::from_reported_provider_model(
                                        assistant.provider.clone(),
                                        actual_model.to_owned(),
                                        crate::evidence::UnknownReason::NotReported,
                                    )
                                };
                                match actual {
                                    Ok(actual) => {
                                        emit_evidence(
                                            &evidence_sink,
                                            &mut identities,
                                            &mut evidence_health,
                                            run,
                                            Some(turn),
                                            provider_call,
                                            None,
                                            crate::evidence::CallKind::Provider,
                                            crate::evidence::EvidencePayload::Provider(
                                                provider_evidence.with_actual(actual),
                                            ),
                                        );
                                    }
                                    Err(_) if evidence_sink.is_some() => evidence_health
                                        .advance_on_failure(
                                            crate::evidence::EvidenceFailureCode::Emission,
                                        ),
                                    Err(_) => {}
                                }
                            }

                            let _ =
                                finish_turn(hooks, &events, &state, &agent_msg, &[], &cancel).await;
                        }

                        // The underlying provider error is classified regardless of whether
                        // retries were attempted, so callers see what actually failed.
                        let err = AgentError::from(cause);
                        let diagnostic = Diagnostic::from(&err);
                        observe_provider_failure(&diagnostic_sink, diagnostic);
                        finish_with_error!(err);
                    }
                }
            }

            let err = AgentError::ProviderProtocol {
                detail: opi_ai::provider::ProviderErrorSummary::redacted(),
            };
            let diagnostic = Diagnostic::from(&err);
            observe_provider_failure(&diagnostic_sink, diagnostic);
            finish_with_error!(err);
        }

        let turn_decision = match finish_turn(
            hooks,
            &events,
            &state,
            &completed_message,
            &turn_tool_results,
            &cancel,
        )
        .await
        {
            Ok(decision) => decision,
            Err(error) => {
                if matches!(error, AgentError::Cancelled) {
                    observe(&diagnostic_sink, cancelled_diagnostic("during_finish_turn"));
                }
                finish_with_error!(error);
            }
        };

        // A retried turn that reached a terminal outcome emits the retry-success
        // event here (runs for every 'stream exit path, including the Done-event
        // break that skips the post-while-loop emission above).
        if retry_admitted > 0 {
            events
                .emit(AgentEvent::AutoRetryEnd {
                    success: true,
                    attempt: retry_admitted,
                    final_error: None,
                })
                .await;
            observe(
                &diagnostic_sink,
                Diagnostic::new(
                    Severity::Info,
                    CODE_PROVIDER_RETRY_SUCCEEDED,
                    SOURCE_PROVIDER,
                    "provider request succeeded after retry",
                )
                .details(json!({ "attempts": retry_admitted })),
            );
        }

        completed_turns = completed_turns.saturating_add(1);
        if cancel.is_cancelled() {
            observe(&diagnostic_sink, cancelled_diagnostic("after_turn_end"));
            finish_with_error!(AgentError::Cancelled);
        }
        if turn_decision == TurnDecision::Stop {
            finish_success!();
        }

        // A terminating batch suppresses automatic tool continuation, but
        // queued steering or follow-up can still warrant another turn.
        pending_steering = drain_queue(&context.steering_queue);
        if pending_steering.is_empty() && (!has_tools_pending || turn_terminate) {
            pending_follow_up = pop_follow_up(&context.follow_up_queue);
            if pending_follow_up.is_empty() && turn_decision != TurnDecision::Continue {
                finish_success!();
            }
        }

        // Prepare only an already-warranted next turn. Pending input stays
        // outside the candidate so complete replacement cannot discard it.
        let prep_ctx = PrepareNextTurnContext {
            state: state.clone(),
            tool_results: turn_tool_results,
            terminate: turn_terminate,
            turn: completed_turns,
        };
        let preparation_health_generation = evidence_health.generation();
        let prepared_next_turn = {
            let evidence = PreparationEvidence {
                provider_calls: &mut preparation_calls,
                events: &events,
                sink: &evidence_sink,
                identities: &mut identities,
                health: &mut evidence_health,
                turn,
                pending: &mut pending_preparation,
                uncertain_outcome: &mut preparation_uncertainty,
            };
            tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(AgentError::Cancelled),
                prepared = hooks.prepare_next_turn_transaction(prep_ctx, cancel.clone(), evidence) => prepared,
            }
        };
        let prepared_next_turn = match prepared_next_turn {
            Ok(candidate) => {
                commit_preparation(
                    hooks,
                    &collection,
                    candidate,
                    &[],
                    cancel.clone(),
                    PreparationEvidence {
                        provider_calls: &mut preparation_calls,
                        events: &events,
                        sink: &evidence_sink,
                        identities: &mut identities,
                        health: &mut evidence_health,
                        turn,
                        pending: &mut pending_preparation,
                        uncertain_outcome: &mut preparation_uncertainty,
                    },
                )
                .await
            }
            Err(error) => Err(error),
        };
        settle_preparation_calls(&mut preparation_calls, &cancel).await;
        let prepared_next_turn = prepared_next_turn.and_then(|prepared| {
            let mut externally_committed = false;
            if let Some((candidate, commit)) = prepared {
                if commit == PreparationCommit::ExternalStateCommitted {
                    externally_committed = true;
                    committed_state = Some(candidate.clone());
                }
                state = candidate;
            }
            if !pending_preparation.is_empty() {
                return Err(AgentError::Hook(
                    "preparation did not settle its compaction".to_owned(),
                ));
            }
            if preparation_uncertainty.is_some() {
                return Err(AgentError::Hook(
                    "preparation left an uncertain external effect".to_owned(),
                ));
            }
            if !evidence_health.is_healthy()
                && (externally_committed
                    || evidence_health.generation() != preparation_health_generation)
            {
                return Err(AgentError::EvidenceFinalization(
                    "preparation evidence is incomplete; next dispatch withheld".to_owned(),
                ));
            }
            if cancel.is_cancelled() {
                return Err(AgentError::Cancelled);
            }
            Ok(())
        });
        match prepared_next_turn {
            Ok(()) => {}
            Err(error) => {
                // Preserve dequeued, undelivered user input ahead of anything
                // queued while preparation ran, including on validation failure.
                restore_queue(&context.steering_queue, pending_steering);
                restore_queue(&context.follow_up_queue, pending_follow_up);
                if matches!(&error, AgentError::Cancelled) {
                    observe(
                        &diagnostic_sink,
                        cancelled_diagnostic("during_prepare_next_turn"),
                    );
                }
                finish_with_error!(error);
            }
        }

        // Preparation can suspend for compaction. Poll again only when no
        // earlier steering or follow-up was selected for the upcoming turn.
        if pending_steering.is_empty() && pending_follow_up.is_empty() {
            pending_steering = drain_queue(&context.steering_queue);
        }
    }
}

async fn finish_turn(
    hooks: &dyn AgentHooks,
    events: &LoopEventSink,
    state: &NextTurnState,
    message: &AgentMessage,
    tool_results: &[ToolResultMessage],
    cancel: &CancellationToken,
) -> Result<TurnDecision, AgentError> {
    let context = FinishTurnContext {
        state,
        message,
        tool_results,
    };
    let terminal_failure = matches!(message,
        AgentMessage::Llm(Message::Assistant(assistant))
            if matches!(assistant.stop_reason, StopReason::Error | StopReason::Aborted)
    );
    let decision = if terminal_failure {
        hooks.finish_turn(context, cancel.clone()).await
    } else {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(AgentError::Cancelled),
            decision = hooks.finish_turn(context, cancel.clone()) => decision,
        }
    };
    events
        .emit(AgentEvent::TurnEnd {
            message: message.clone(),
            tool_results: tool_results.to_vec(),
        })
        .await;
    decision
}

/// Observe a provider failure using its preclassified diagnostic.
fn observe_provider_failure(sink: &Option<Arc<dyn DiagnosticSink>>, diagnostic: Diagnostic) {
    observe(sink, diagnostic);
}

/// Terminal outcome of one consumed provider stream event.
enum StreamTerminal {
    /// The event was informational; the stream has not reached a terminal.
    Pending,
    /// The provider delivered the completed assistant message normally.
    Done(Box<opi_ai::message::AssistantMessage>),
}

impl StreamTerminal {
    fn into_message(self) -> Option<opi_ai::message::AssistantMessage> {
        match self {
            StreamTerminal::Pending => None,
            StreamTerminal::Done(message) => Some(*message),
        }
    }
}

#[derive(Default)]
struct AssistantDisplay {
    started: bool,
    open_text: Option<usize>,
    open_thinking: Option<usize>,
}

impl AssistantDisplay {
    fn observe(&mut self, event: &opi_ai::AssistantStreamEvent) {
        use opi_ai::AssistantStreamEvent::*;
        match event {
            Start { .. } => self.started = true,
            TextStart { content_index, .. } => self.open_text = Some(*content_index),
            ThinkingStart { content_index, .. } => self.open_thinking = Some(*content_index),
            TextEnd { .. } => self.open_text = None,
            ThinkingEnd { .. } => self.open_thinking = None,
            _ => {}
        }
    }

    fn closes_open_block(&self, event: &opi_ai::AssistantStreamEvent) -> bool {
        match event {
            opi_ai::AssistantStreamEvent::TextEnd { content_index, .. } => {
                self.open_text == Some(*content_index)
            }
            opi_ai::AssistantStreamEvent::ThinkingEnd { content_index, .. } => {
                self.open_thinking == Some(*content_index)
            }
            _ => false,
        }
    }
}

async fn cancel_turn_stream(
    stream: &mut StartedChatStream,
    display: &mut AssistantDisplay,
    events: &LoopEventSink,
) -> AssistantMessage {
    let mut ends = Vec::new();
    if stream.can_drain_cancellation() {
        let grace = tokio::time::sleep(Duration::from_millis(250));
        tokio::pin!(grace);
        loop {
            let item = tokio::select! {
                biased;
                _ = &mut grace => break,
                item = stream.next() => item,
            };
            let Some(Ok(event)) = item else { break };
            // Retain only closures of already visible blocks. Cancellation
            // takes priority over buffered deltas and tool or reply terminals.
            if display.closes_open_block(&event) {
                display.observe(&event);
                ends.push(event);
            }
        }
    }
    let partial = match stream.abort().await {
        Ok(message) => message,
        Err(failure) => failure.into_parts().0,
    };
    // The source is released before any asynchronous listener can suspend.
    for end in ends {
        process_stream_event(&end, events).await;
    }
    partial
}

async fn process_stream_event(
    event: &opi_ai::stream::AssistantStreamEvent,
    events: &LoopEventSink,
) -> StreamTerminal {
    use opi_ai::stream::AssistantStreamEvent::*;

    let partial = match event {
        Start { partial } => {
            let msg = AgentMessage::Llm(Message::Assistant(partial.clone()));
            events.emit(AgentEvent::MessageStart { message: msg }).await;
            return StreamTerminal::Pending;
        }
        TextStart { partial, .. }
        | TextDelta { partial, .. }
        | TextEnd { partial, .. }
        | ThinkingStart { partial, .. }
        | ThinkingDelta { partial, .. }
        | ThinkingEnd { partial, .. }
        | ToolCallStart { partial, .. }
        | ToolCallEnd { partial, .. } => partial,
        ToolCallDelta { .. } => {
            events.emit_tool_delta(event).await;
            return StreamTerminal::Pending;
        }
        Done { message, .. } => return StreamTerminal::Done(Box::new(message.clone())),
        // Legacy in-band Error terminals never reach current streams (the
        // ChatStream seam converts them to Err(CallFailure)); retained only
        // for the versioned historical reader path in `event.rs`.
        Error { .. } => return StreamTerminal::Pending,
        _ => return StreamTerminal::Pending,
    };
    events
        .emit(AgentEvent::MessageUpdate {
            message: AgentMessage::Llm(Message::Assistant(partial.clone())),
            assistant_event: Box::new(event.clone()),
        })
        .await;
    StreamTerminal::Pending
}

async fn emit_assistant_end(events: &LoopEventSink, message: &AgentMessage, started: bool) {
    if started {
        events
            .emit(AgentEvent::MessageEnd {
                message: message.clone(),
            })
            .await;
    } else {
        events.emit_message(message.clone()).await;
    }
}

fn restore_queue(queue: &Option<Arc<Mutex<VecDeque<String>>>>, messages: Vec<String>) {
    if let Some(queue) = queue {
        let mut queue = queue.lock().unwrap();
        for message in messages.into_iter().rev() {
            queue.push_front(message);
        }
    }
}

fn drain_queue(queue: &Option<Arc<Mutex<VecDeque<String>>>>) -> Vec<String> {
    match queue {
        Some(q) => {
            let mut q = q.lock().unwrap();
            q.drain(..).collect()
        }
        None => vec![],
    }
}

fn pop_follow_up(queue: &Option<Arc<Mutex<VecDeque<String>>>>) -> Vec<String> {
    match queue {
        Some(q) => {
            let mut q = q.lock().unwrap();
            match q.pop_front() {
                Some(msg) => vec![msg],
                None => vec![],
            }
        }
        None => vec![],
    }
}

fn user_text_message(text: String) -> AgentMessage {
    AgentMessage::Llm(Message::User(UserMessage {
        content: vec![InputContent::Text { text }],
        timestamp_ms: opi_ai::time::now_ms(),
    }))
}

/// Record a diagnostic into the optional sink. A `None` sink disables
/// diagnostic emission without any other observable effect.
fn observe(sink: &Option<Arc<dyn DiagnosticSink>>, diagnostic: Diagnostic) {
    if let Some(sink) = sink {
        sink.record(diagnostic);
    }
}

/// Mint the next monotonic sequence and emit one evidence record through the
/// bound sink. Identities are minted immediately before emission so correlation
/// precedes any external effect. A `None` sink is the capture-disabled default:
/// nothing is minted or emitted and execution behavior is unchanged. An
/// emission failure advances the run's versioned health; incomplete evidence
/// cannot produce a finalized manifest and must be explicitly abandoned.
///
/// The full run/turn/call/parent/kind/payload correlation tuple is intrinsic
/// to one evidence record, so the argument count is the minimal honest shape.
#[allow(clippy::too_many_arguments)]
fn emit_evidence(
    sink: &Option<Arc<dyn crate::evidence::EvidenceSink>>,
    identities: &mut crate::evidence::IdentityAllocator,
    health: &mut crate::evidence::EvidenceHealth,
    run: crate::evidence::RunId,
    turn: Option<crate::evidence::TurnId>,
    call: crate::evidence::CallId,
    parent: Option<crate::evidence::CallId>,
    kind: crate::evidence::CallKind,
    payload: crate::evidence::EvidencePayload,
) -> bool {
    if let Some(sink) = sink.as_ref() {
        let sequence = identities.next_sequence();
        let record = crate::evidence::EvidenceRecord {
            run,
            turn,
            call,
            parent,
            sequence,
            kind,
            payload,
        };
        if let Err(err) = sink.emit(&record) {
            // An emission failure advances the run's versioned health
            // immediately. The run preserves the actual execution outcome; a
            // finalized manifest is withheld once health is incomplete, and the
            // evidence lifecycle must be explicitly abandoned.
            health.advance_on_failure(err.failure_code());
            return false;
        }
    }
    true
}

/// Build an informational cancellation diagnostic tagged with the lifecycle
/// phase that observed the cancel. Cancellation is harness/user-initiated, so
/// it is `Info`, not an error.
fn cancelled_diagnostic(phase: &str) -> Diagnostic {
    Diagnostic::new(
        Severity::Info,
        CODE_AGENT_CANCELLED,
        SOURCE_AGENT,
        "agent run cancelled",
    )
    .details(json!({ "phase": phase }))
}
