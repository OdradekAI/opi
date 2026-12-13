//! Tool batch admission, execution, and source-ordered results.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

use futures_util::{StreamExt, stream::FuturesUnordered};
use opi_ai::message::{Message, ToolCall, ToolNotExecutedReason, ToolResultMessage};
use serde_json::json;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use super::{cancelled_diagnostic, emit_evidence, observe};
use crate::authority::{InvocationContext, ToolAuthorizer, ToolRegistry};
use crate::diagnostic::code::*;
use crate::diagnostic::{Diagnostic, SOURCE_TOOL, Severity};
use crate::diagnostic_sink::DiagnosticSink;
use crate::event::{AgentEvent, LoopEventSink, OwnedEventDelivery};
use crate::evidence::{CallId, EvidenceHealth, EvidenceSink, IdentityAllocator, RunId, TurnId};
use crate::hooks::{
    AfterToolCallContext, AfterToolCallResult, AgentHooks, BeforeToolCallContext,
    BeforeToolCallResult,
};
use crate::loop_types::AgentError;
use crate::message::AgentMessage;
use crate::tool::{ExecutionMode, ToolDiagnostic, ToolResult};
use crate::validation;

pub(super) struct ToolBatchContext<'a> {
    pub events: &'a LoopEventSink,
    pub evidence_sink: &'a Option<Arc<dyn EvidenceSink>>,
    pub identities: &'a mut IdentityAllocator,
    pub registry: &'a Arc<ToolRegistry>,
    pub authorizer: Option<&'a Arc<dyn ToolAuthorizer>>,
    pub evidence_health: &'a mut EvidenceHealth,
    pub run: RunId,
    pub turn: TurnId,
    pub provider_call: CallId,
    pub invocation_context: &'a InvocationContext,
    pub context: &'a mut Vec<AgentMessage>,
    pub hooks: &'a dyn AgentHooks,
    pub cancel: &'a CancellationToken,
    pub diagnostic_sink: &'a Option<Arc<dyn DiagnosticSink>>,
}

pub(super) struct CompletedToolBatch {
    pub tool_results: Vec<ToolResultMessage>,
    pub all_terminate: bool,
    pub terminal_error: Option<AgentError>,
}

enum ToolNotification {
    Progress(Box<AgentEvent>),
    ProgressDelivered(oneshot::Sender<()>),
}

pub(super) async fn run_tool_batch(
    tool_calls: Vec<ToolCall>,
    output_truncated: bool,
    batch: ToolBatchContext<'_>,
) -> Result<CompletedToolBatch, AgentError> {
    let ToolBatchContext {
        events,
        evidence_sink,
        identities,
        registry,
        authorizer,
        evidence_health,
        run,
        turn,
        provider_call,
        invocation_context,
        context,
        hooks,
        cancel,
        diagnostic_sink,
    } = batch;

    // Pre-mint one Tool call identity per proposed tool call,
    // before any executes, so correlation precedes the tool's
    // external effect.
    let tool_call_ids: Vec<crate::evidence::CallId> = (0..tool_calls.len())
        .map(|_| identities.next_call())
        .collect();
    let mut tool_results = Vec::new();
    let mut terminate_flags = Vec::new();
    let mut tool_terminal_error = None;

    if output_truncated {
        // The terminal applies to the whole response, including calls
        // whose arguments happen to parse. None may cross preflight.
        for (tool_index, tc) in tool_calls.iter().enumerate() {
            let parsed = parse_tool_call_arguments(tc.clone());
            events
                .emit(AgentEvent::ToolExecutionStart {
                    tool_call_id: parsed.tool_call.id.clone(),
                    tool_name: parsed.tool_call.name.clone(),
                    args: parsed.args_for_event.clone(),
                })
                .await;
            let executed = ExecutedTool::not_executed(
                error_text_result(format!(
                    "Tool call \"{}\" was not executed: the response hit the output token limit, so its arguments may be truncated. Re-issue the tool call with complete arguments.",
                    parsed.tool_call.name,
                )),
                ToolNotExecutedReason::OutputLimit,
            );
            events.emit(tool_end_event(&parsed, &executed.result)).await;
            let mut completion = ToolCompletion {
                events,
                evidence_sink,
                identities,
                registry,
                evidence_health,
                run,
                turn,
                provider_call,
                invocation_context,
                tool_results: &mut tool_results,
                terminate_flags: &mut terminate_flags,
                tool_terminal_error: &mut tool_terminal_error,
                context,
            };
            record_tool_call(
                &mut completion,
                &parsed,
                tool_call_ids[tool_index],
                executed,
            )
            .await;
        }
    } else if tool_calls.iter().any(|tc| {
        registry
            .get(tc.name.as_str())
            .map(|r| r.implementation.execution_mode() == ExecutionMode::Sequential)
            .unwrap_or(true)
    }) {
        for (tool_index, tc) in tool_calls.iter().enumerate() {
            let parsed = parse_tool_call_arguments(tc.clone());

            events
                .emit(AgentEvent::ToolExecutionStart {
                    tool_call_id: parsed.tool_call.id.clone(),
                    tool_name: parsed.tool_call.name.clone(),
                    args: parsed.args_for_event.clone(),
                })
                .await;

            let executed = match &parsed.parsed_args {
                Ok(args) => {
                    let mut tool_evidence = ToolEvidenceContext {
                        sink: evidence_sink,
                        identities,
                        run,
                        turn,
                        call: tool_call_ids[tool_index],
                        parent: provider_call,
                        invocation: invocation_binding(invocation_context),
                    };
                    let (updates, mut pending) = mpsc::unbounded_channel();
                    let execute = execute_tool(
                        &parsed.tool_call.id,
                        &parsed.tool_call.name,
                        args,
                        parsed.tool_call.arguments_error.as_deref(),
                        run,
                        turn,
                        tool_call_ids[tool_index],
                        invocation_context.clone(),
                        registry,
                        authorizer,
                        evidence_health,
                        Some(&mut tool_evidence),
                        hooks,
                        context,
                        cancel.clone(),
                        diagnostic_sink,
                        updates,
                    );
                    let deliver = async {
                        while let Some(notification) = pending.recv().await {
                            match notification {
                                ToolNotification::Progress(event) => events.emit(*event).await,
                                ToolNotification::ProgressDelivered(ack) => {
                                    let _ = ack.send(());
                                }
                            }
                        }
                    };
                    let (executed, ()) = tokio::join!(execute, deliver);
                    match executed {
                        Ok(result) => result,
                        Err(err) => {
                            if matches!(err, AgentError::Cancelled) {
                                observe(
                                    diagnostic_sink,
                                    cancelled_diagnostic("during_tool_preflight"),
                                );
                            }
                            return Err(err);
                        }
                    }
                }
                Err(parse_error) => ExecutedTool::not_executed(
                    malformed_tool_arguments_result(
                        &parsed.tool_call.name,
                        parse_error,
                        diagnostic_sink,
                    ),
                    ToolNotExecutedReason::InvalidJson,
                ),
            };

            let stops_sequential_batch = executed.terminal_error.is_some();
            events.emit(tool_end_event(&parsed, &executed.result)).await;
            let mut completion = ToolCompletion {
                events,
                evidence_sink,
                identities,
                registry,
                evidence_health,
                run,
                turn,
                provider_call,
                invocation_context,
                tool_results: &mut tool_results,
                terminate_flags: &mut terminate_flags,
                tool_terminal_error: &mut tool_terminal_error,
                context,
            };
            record_tool_call(
                &mut completion,
                &parsed,
                tool_call_ids[tool_index],
                executed,
            )
            .await;
            if stops_sequential_batch {
                // The remaining source-ordered calls never cross
                // preflight or execution after cancellation or an
                // uncertain external effect. Controlled results keep
                // the assistant/tool-result structure complete without
                // fabricating execution evidence for calls that did not
                // launch.
                for skipped in tool_calls.iter().skip(tool_index + 1) {
                    let skipped = skipped_after_terminal_result(skipped);
                    tool_results.push(skipped.clone());
                    let message = AgentMessage::Llm(Message::ToolResult(skipped));
                    context.push(message.clone());
                    events.emit_message(message).await;
                }
                break;
            }
        }
    } else {
        let mut parsed_calls = Vec::with_capacity(tool_calls.len());
        for tc in &tool_calls {
            let parsed = parse_tool_call_arguments(tc.clone());
            events
                .emit(AgentEvent::ToolExecutionStart {
                    tool_call_id: parsed.tool_call.id.clone(),
                    tool_name: parsed.tool_call.name.clone(),
                    args: parsed.args_for_event.clone(),
                })
                .await;
            parsed_calls.push(parsed);
        }

        // Resolve, hook, schema-check, authorize, emit, and
        // freshness-check every call in deterministic source
        // order before any parallel launch. Call-local rejections
        // retain their results; evidence/freshness invalidation
        // aborts the entire not-yet-launched batch.
        let mut preflights = Vec::with_capacity(parsed_calls.len());
        for (tool_index, parsed) in parsed_calls.iter().enumerate() {
            let preflight = match &parsed.parsed_args {
                Ok(args) => {
                    let mut tool_evidence = ToolEvidenceContext {
                        sink: evidence_sink,
                        identities,
                        run,
                        turn,
                        call: tool_call_ids[tool_index],
                        parent: provider_call,
                        invocation: invocation_binding(invocation_context),
                    };
                    match preflight_tool(
                        &parsed.tool_call.id,
                        &parsed.tool_call.name,
                        args,
                        parsed.tool_call.arguments_error.as_deref(),
                        run,
                        turn,
                        tool_call_ids[tool_index],
                        invocation_context.clone(),
                        registry,
                        authorizer,
                        evidence_health,
                        Some(&mut tool_evidence),
                        hooks,
                        context,
                        cancel.clone(),
                        diagnostic_sink,
                    )
                    .await
                    {
                        Ok(preflight) => preflight,
                        Err(err) => {
                            if matches!(err, AgentError::Cancelled) {
                                observe(
                                    diagnostic_sink,
                                    cancelled_diagnostic("during_tool_preflight"),
                                );
                            }
                            return Err(err);
                        }
                    }
                }
                Err(parse_error) => ToolPreflight::Rejected(
                    malformed_tool_arguments_result(
                        &parsed.tool_call.name,
                        parse_error,
                        diagnostic_sink,
                    ),
                    ToolNotExecutedReason::InvalidJson,
                ),
            };
            preflights.push(preflight);
        }

        let launch_generation = evidence_health.generation();
        let batch_is_invalid = preflights.iter().any(|preflight| {
            matches!(preflight, ToolPreflight::BatchInvalid(_))
                || matches!(
                    preflight,
                    ToolPreflight::Ready(prepared)
                        if prepared.evidence_health_generation
                            != launch_generation
                )
        });

        if cancel.is_cancelled() {
            observe(
                diagnostic_sink,
                cancelled_diagnostic("before_parallel_tool_launch"),
            );
            return Err(AgentError::Cancelled);
        }

        let results = if !batch_is_invalid {
            let (updates, mut updates_rx) = mpsc::unbounded_channel();
            let mut running = preflights
                .into_iter()
                .zip(&parsed_calls)
                .enumerate()
                .map(|(index, (preflight, parsed))| {
                    let registry = registry.clone();
                    let cancel = cancel.clone();
                    let diagnostic_sink = diagnostic_sink.clone();
                    let updates = updates.clone();
                    async move {
                        let executed = match preflight {
                            ToolPreflight::Ready(prepared) => {
                                execute_prepared_tool(
                                    &parsed.tool_call.id,
                                    &parsed.tool_call.name,
                                    &parsed.args_for_event,
                                    prepared,
                                    &registry,
                                    hooks,
                                    cancel,
                                    &diagnostic_sink,
                                    updates,
                                )
                                .await
                            }
                            ToolPreflight::Rejected(result, reason) => {
                                ExecutedTool::not_executed(result, reason)
                            }
                            ToolPreflight::BatchInvalid(_) => {
                                unreachable!("valid parallel batch contains no batch-invalid call")
                            }
                        };
                        (index, executed)
                    }
                })
                .collect::<FuturesUnordered<_>>();
            // Poll the tool futures and progress queue in one owner task. A
            // completion is already the value produced by the future, so it
            // does not need a second unbounded-queue hop or a boxed payload.
            // The progress-delivered acknowledgement still keeps callback
            // events ahead of the corresponding completion and after-hook.
            let mut ordered: Vec<Option<ExecutedTool>> =
                (0..parsed_calls.len()).map(|_| None).collect();
            let mut pending_events = VecDeque::new();
            let mut deliveries = FuturesUnordered::<OwnedEventDelivery>::new();
            let mut completed = 0;
            while completed < parsed_calls.len()
                || !pending_events.is_empty()
                || !deliveries.is_empty()
            {
                if deliveries.is_empty()
                    && let Some(event) = pending_events.pop_front()
                    && let Some(delivery) = events.start_owned_delivery(event)
                {
                    deliveries.push(delivery);
                }
                tokio::select! {
                    biased;
                    _ = deliveries.next(), if !deliveries.is_empty() => {}
                    notification = updates_rx.recv() => {
                        match notification {
                            Some(ToolNotification::Progress(event)) => events.emit(*event).await,
                            Some(ToolNotification::ProgressDelivered(ack)) => {
                                let _ = ack.send(());
                            }
                            None => {
                                // All tool futures have released their update
                                // sender. Keep collecting their results.
                            }
                        }
                    }
                    result = running.next() => {
                        let Some((index, executed)) = result else {
                            break;
                        };
                        pending_events
                            .push_back(tool_end_event(&parsed_calls[index], &executed.result));
                        ordered[index] = Some(executed);
                        completed += 1;
                    }
                }
            }
            ordered
                .into_iter()
                .map(|result| result.expect("all tool futures completed"))
                .collect::<Vec<_>>()
        } else {
            preflights
                .into_iter()
                .map(|preflight| match preflight {
                    ToolPreflight::Ready(_) => ExecutedTool::not_executed(
                        denial_result(
                            "parallel_preflight_aborted",
                            "parallel tool batch failed preflight; execution denied",
                        ),
                        ToolNotExecutedReason::InterruptedBeforeExecution,
                    ),
                    ToolPreflight::Rejected(result, reason) => {
                        ExecutedTool::not_executed(result, reason)
                    }
                    ToolPreflight::BatchInvalid(result) => ExecutedTool::not_executed(
                        result,
                        ToolNotExecutedReason::InterruptedBeforeExecution,
                    ),
                })
                .collect()
        };

        for (tool_index, (parsed, executed)) in parsed_calls.iter().zip(results).enumerate() {
            if batch_is_invalid {
                events.emit(tool_end_event(parsed, &executed.result)).await;
            }
            let mut completion = ToolCompletion {
                events,
                evidence_sink,
                identities,
                registry,
                evidence_health,
                run,
                turn,
                provider_call,
                invocation_context,
                tool_results: &mut tool_results,
                terminate_flags: &mut terminate_flags,
                tool_terminal_error: &mut tool_terminal_error,
                context,
            };
            record_tool_call(&mut completion, parsed, tool_call_ids[tool_index], executed).await;
        }
    }

    let all_terminate = !terminate_flags.is_empty() && terminate_flags.iter().all(|t| *t);

    Ok(CompletedToolBatch {
        tool_results,
        all_terminate,
        terminal_error: tool_terminal_error,
    })
}

#[derive(Clone)]
struct ParsedToolCall {
    tool_call: ToolCall,
    args_for_event: serde_json::Value,
    parsed_args: Result<serde_json::Value, String>,
}

fn parse_tool_call_arguments(tool_call: ToolCall) -> ParsedToolCall {
    match serde_json::from_str::<serde_json::Value>(&tool_call.arguments) {
        Ok(args) => ParsedToolCall {
            tool_call,
            args_for_event: args.clone(),
            parsed_args: Ok(args),
        },
        Err(err) => ParsedToolCall {
            tool_call,
            args_for_event: serde_json::Value::Null,
            parsed_args: Err(err.to_string()),
        },
    }
}

fn malformed_tool_arguments_result(
    tool_name: &str,
    parse_error: &str,
    sink: &Option<Arc<dyn DiagnosticSink>>,
) -> ToolResult {
    observe(
        sink,
        tool_diagnostic(
            CODE_TOOL_VALIDATION_FAILED,
            tool_name,
            "tool arguments were not valid JSON",
        ),
    );
    ToolResult {
        content: vec![opi_ai::message::OutputContent::Text {
            text: format!("tool arguments were not valid JSON: {parse_error}"),
        }],
        details: None,
        is_error: true,
        terminate: false,
        truncated: false,
        diagnostics: vec![],
    }
}

fn skipped_after_terminal_result(tool_call: &ToolCall) -> ToolResultMessage {
    ToolResultMessage {
        tool_call_id: tool_call.id.clone(),
        tool_name: tool_call.name.clone(),
        content: vec![opi_ai::message::OutputContent::Text {
            text: "tool was not executed because a prior sequential call ended the run".to_owned(),
        }],
        details: None,
        is_error: true,
        not_executed: Some(ToolNotExecutedReason::InterruptedBeforeExecution),
        truncated: false,
        timestamp_ms: opi_ai::time::now_ms(),
    }
}

/// Outcome of mandatory trusted authorization for one resolved, validated call.
#[derive(Clone)]
enum Authorized {
    /// A fresh `Allow` whose registration, capability, and evidence-health
    /// generation all match the current call.
    AllowFresh {
        authorization: crate::tool::ToolExecutionAuthorization,
        evidence_health_generation: crate::evidence::EvidenceGeneration,
    },
    /// Zero-execution denial (authorizer denial, stale generation, or authorizer
    /// error/unavailability). `stable_code` and `redacted_reason` are secret-free.
    Deny {
        stable_code: String,
        redacted_reason: String,
        scope: AuthorizationRejectionScope,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AuthorizationRejectionScope {
    Call,
    Batch,
}

struct ToolEvidenceContext<'a> {
    sink: &'a Option<Arc<dyn crate::evidence::EvidenceSink>>,
    identities: &'a mut crate::evidence::IdentityAllocator,
    run: crate::evidence::RunId,
    turn: crate::evidence::TurnId,
    call: crate::evidence::CallId,
    parent: crate::evidence::CallId,
    invocation: Result<crate::evidence::InvocationBinding, crate::evidence::OpaqueIdentityError>,
}

fn emit_tool_authorization_evidence(
    evidence: &mut ToolEvidenceContext<'_>,
    health: &mut crate::evidence::EvidenceHealth,
    registration: &crate::authority::RegisteredTool,
    decision: &Authorized,
) -> bool {
    let facts = evidence
        .invocation
        .as_ref()
        .map_err(|error| crate::evidence::ToolEvidenceFactError::from(*error))
        .and_then(|invocation| {
            crate::evidence::ToolEvidenceFacts::authorization(
                registration.provider_visible_name.clone(),
                registration.registration_id.as_str().to_owned(),
                registration.capability.clone(),
                invocation.clone(),
                authorization_evidence_facts(decision)?,
            )
        });
    emit_tool_facts(evidence, health, facts)
}

fn emit_tool_outcome_evidence(
    evidence: &mut ToolEvidenceContext<'_>,
    health: &mut crate::evidence::EvidenceHealth,
    registry: &crate::authority::ToolRegistry,
    result: &ToolResultMessage,
    outcome: crate::evidence::ToolExecutionOutcome,
) {
    let registration = registry.get(result.tool_name.as_str());
    let facts = evidence
        .invocation
        .as_ref()
        .map_err(|error| crate::evidence::ToolEvidenceFactError::from(*error))
        .and_then(|invocation| {
            crate::evidence::ToolEvidenceFacts::outcome(
                result.tool_name.clone(),
                registration.map(|item| item.registration_id.as_str()),
                registration.map(|item| item.capability.clone()),
                invocation.clone(),
                outcome,
            )
        });
    emit_tool_facts(evidence, health, facts);
}

fn emit_tool_facts(
    evidence: &mut ToolEvidenceContext<'_>,
    health: &mut crate::evidence::EvidenceHealth,
    facts: Result<crate::evidence::ToolEvidenceFacts, crate::evidence::ToolEvidenceFactError>,
) -> bool {
    match facts {
        Ok(facts) => emit_evidence(
            evidence.sink,
            evidence.identities,
            health,
            evidence.run,
            Some(evidence.turn),
            evidence.call,
            Some(evidence.parent),
            crate::evidence::CallKind::Tool,
            crate::evidence::EvidencePayload::Tool(facts),
        ),
        Err(_) if evidence.sink.is_some() => {
            health.advance_on_failure(crate::evidence::EvidenceFailureCode::Emission);
            false
        }
        Err(_) => true,
    }
}

fn invocation_binding(
    context: &crate::authority::InvocationContext,
) -> Result<crate::evidence::InvocationBinding, crate::evidence::OpaqueIdentityError> {
    match context {
        crate::authority::InvocationContext::NoSession => {
            Ok(crate::evidence::InvocationBinding::NoSession)
        }
        crate::authority::InvocationContext::Session(reference) => {
            crate::evidence::InvocationBinding::session(reference.clone())
        }
    }
}

fn authorization_evidence_facts(
    decision: &Authorized,
) -> Result<crate::evidence::ToolAuthorizationFacts, crate::evidence::OpaqueIdentityError> {
    match decision {
        Authorized::AllowFresh { authorization, .. } => {
            Ok(crate::evidence::ToolAuthorizationFacts::Allowed {
                policy_ref: authorization.policy_ref.clone(),
                permission_ref: authorization.permission_ref.clone(),
                permission_scope: authorization.permission_scope.clone(),
                scoped_grant_ref: authorization.scoped_grant_ref.clone(),
            })
        }
        Authorized::Deny {
            stable_code,
            redacted_reason,
            ..
        } => crate::evidence::ToolAuthorizationFacts::denied(stable_code.clone(), redacted_reason),
    }
}

/// Resolve a current trusted `Allow` for one call: authorize against the
/// current evidence-health snapshot, verify the returned `Allow` still matches
/// the registration/capability/generation, and reauthorize once if it is stale.
/// An authorizer error, denial, or a persistently stale generation all yield
/// [`Authorized::Deny`] with zero execution (AUT-003/005).
///
/// `evidence_health` is the loop's current run-local snapshot. A stale decision
/// is requested once more against that snapshot; the caller separately emits
/// authorization evidence and verifies the live generation before launch.
#[allow(clippy::too_many_arguments)] // one immutable authorization request assembled at this boundary
async fn authorize_and_verify(
    authorizer: &dyn crate::authority::ToolAuthorizer,
    registration: &crate::authority::RegisteredTool,
    args: &serde_json::Value,
    evidence_health: crate::evidence::EvidenceHealth,
    run_id: crate::evidence::RunId,
    turn_id: crate::evidence::TurnId,
    call_id: crate::evidence::CallId,
    invocation_context: crate::authority::InvocationContext,
    cancel: CancellationToken,
) -> Result<Authorized, AgentError> {
    for attempt in 0..2u8 {
        if cancel.is_cancelled() {
            return Err(AgentError::Cancelled);
        }
        let request = crate::authority::ToolAuthorizationRequest {
            run_id,
            turn_id,
            call_id,
            invocation_context: invocation_context.clone(),
            registration_id: registration.registration_id.clone(),
            capability: registration.capability.clone(),
            arguments: args.clone(),
            evidence_health: evidence_health.clone(),
        };
        let pending_decision = authorizer.authorize(request, cancel.clone());
        let decision = match tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(AgentError::Cancelled),
            decision = pending_decision => decision,
        } {
            Ok(decision) => decision,
            Err(_) => {
                return Ok(Authorized::Deny {
                    stable_code: "authorization_unavailable".to_owned(),
                    redacted_reason: "authorizer failed to reach a decision; execution denied"
                        .to_owned(),
                    scope: AuthorizationRejectionScope::Call,
                });
            }
        };
        match decision {
            crate::authority::AuthorizationDecision::Deny {
                stable_code,
                redacted_reason,
            } => {
                return Ok(Authorized::Deny {
                    stable_code,
                    redacted_reason,
                    scope: AuthorizationRejectionScope::Call,
                });
            }
            crate::authority::AuthorizationDecision::Allow {
                policy_ref,
                permission_ref,
                permission_scope,
                scoped_grant_ref,
                registration_id,
                capability,
                evidence_health_generation,
            } => {
                if registration_id == registration.registration_id
                    && capability == registration.capability
                    && evidence_health_generation == evidence_health.generation()
                {
                    return Ok(Authorized::AllowFresh {
                        authorization: crate::tool::ToolExecutionAuthorization {
                            policy_ref,
                            permission_ref,
                            permission_scope,
                            scoped_grant_ref,
                        },
                        evidence_health_generation,
                    });
                }
                // Stale: the Allow does not match the current registration,
                // capability, or evidence-health snapshot. Reauthorize once;
                // a still-stale second decision denies with zero execution.
                if attempt > 0 {
                    let generation_mismatch =
                        evidence_health_generation != evidence_health.generation();
                    let identity_mismatch = registration_id != registration.registration_id
                        || capability != registration.capability;
                    return Ok(if generation_mismatch {
                        Authorized::Deny {
                            stable_code: "authorization_stale".to_owned(),
                            redacted_reason: "authorization Allow was stale; execution denied"
                                .to_owned(),
                            scope: AuthorizationRejectionScope::Batch,
                        }
                    } else if identity_mismatch {
                        Authorized::Deny {
                            stable_code: "authorization_mismatch".to_owned(),
                            redacted_reason:
                                "authorization Allow did not match the resolved tool; execution denied"
                                    .to_owned(),
                            scope: AuthorizationRejectionScope::Call,
                        }
                    } else {
                        unreachable!("a matching Allow returns before stale classification")
                    });
                }
            }
        }
    }
    unreachable!("authorize_and_verify loops at most twice before returning")
}

struct PreparedToolExecution {
    args: serde_json::Value,
    authorization: crate::tool::ToolExecutionAuthorization,
    evidence_health_generation: crate::evidence::EvidenceGeneration,
}

struct ExecutedTool {
    result: ToolResult,
    outcome: crate::evidence::ToolExecutionOutcome,
    terminal_error: Option<AgentError>,
    not_executed: Option<ToolNotExecutedReason>,
}

impl ExecutedTool {
    fn not_executed(result: ToolResult, reason: ToolNotExecutedReason) -> Self {
        let outcome = if result.is_error {
            crate::evidence::ToolExecutionOutcome::Failed
        } else {
            crate::evidence::ToolExecutionOutcome::Succeeded
        };
        Self {
            result,
            outcome,
            terminal_error: None,
            not_executed: Some(reason),
        }
    }
}

fn retain_strongest_terminal_error(slot: &mut Option<AgentError>, candidate: AgentError) {
    fn rank(error: &AgentError) -> u8 {
        match error {
            AgentError::Tool(crate::tool::ToolError::CleanupUnknown(_)) => 3,
            AgentError::Tool(crate::tool::ToolError::PartialSideEffect(_)) => 2,
            AgentError::Cancelled | AgentError::Tool(crate::tool::ToolError::Cancelled) => 1,
            _ => 0,
        }
    }

    if slot
        .as_ref()
        .is_none_or(|current| rank(&candidate) > rank(current))
    {
        *slot = Some(candidate);
    }
}

/// Turn-scoped handles threaded through the tool-completion pipeline shared
/// by the sequential and parallel execution arms.
struct ToolCompletion<'a> {
    events: &'a LoopEventSink,
    evidence_sink: &'a Option<Arc<dyn crate::evidence::EvidenceSink>>,
    identities: &'a mut crate::evidence::IdentityAllocator,
    registry: &'a crate::authority::ToolRegistry,
    evidence_health: &'a mut crate::evidence::EvidenceHealth,
    run: crate::evidence::RunId,
    turn: crate::evidence::TurnId,
    provider_call: crate::evidence::CallId,
    invocation_context: &'a crate::authority::InvocationContext,
    tool_results: &'a mut Vec<ToolResultMessage>,
    terminate_flags: &'a mut Vec<bool>,
    tool_terminal_error: &'a mut Option<AgentError>,
    context: &'a mut Vec<AgentMessage>,
}

fn tool_end_event(parsed: &ParsedToolCall, result: &ToolResult) -> AgentEvent {
    AgentEvent::ToolExecutionEnd {
        tool_call_id: parsed.tool_call.id.clone(),
        tool_name: parsed.tool_call.name.clone(),
        result: serde_json::json!(&result.content),
        details: result.details.clone(),
        truncated: result.truncated,
        is_error: result.is_error,
        diagnostics: result.diagnostics.clone(),
    }
}

/// Record messages and evidence in the order proposed by the model.
/// Completion notifications can precede this writeback.
async fn record_tool_call(
    completion: &mut ToolCompletion<'_>,
    parsed: &ParsedToolCall,
    call: crate::evidence::CallId,
    executed: ExecutedTool,
) {
    let ExecutedTool {
        result,
        outcome,
        terminal_error,
        not_executed,
    } = executed;
    if let Some(error) = terminal_error {
        retain_strongest_terminal_error(completion.tool_terminal_error, error);
    }

    let is_error = result.is_error;
    let truncated = result.truncated;
    completion.terminate_flags.push(result.terminate);
    let trm = ToolResultMessage {
        tool_call_id: parsed.tool_call.id.clone(),
        tool_name: parsed.tool_call.name.clone(),
        content: result.content,
        details: result.details,
        is_error,
        not_executed,
        truncated,
        timestamp_ms: opi_ai::time::now_ms(),
    };
    let mut tool_evidence = ToolEvidenceContext {
        sink: completion.evidence_sink,
        identities: completion.identities,
        run: completion.run,
        turn: completion.turn,
        call,
        parent: completion.provider_call,
        invocation: invocation_binding(completion.invocation_context),
    };
    emit_tool_outcome_evidence(
        &mut tool_evidence,
        completion.evidence_health,
        completion.registry,
        &trm,
        outcome,
    );
    completion.tool_results.push(trm.clone());
    let message = AgentMessage::Llm(Message::ToolResult(trm));
    completion.context.push(message.clone());
    completion.events.emit_message(message).await;
}

enum ToolPreflight {
    Ready(PreparedToolExecution),
    Rejected(ToolResult, ToolNotExecutedReason),
    BatchInvalid(ToolResult),
}

#[allow(clippy::too_many_arguments)] // private helper threading sinks + turn id alongside existing call context
async fn preflight_tool(
    call_id: &str,
    tool_name: &str,
    args: &serde_json::Value,
    arguments_error: Option<&str>,
    run_id: crate::evidence::RunId,
    evidence_turn_id: crate::evidence::TurnId,
    evidence_call_id: crate::evidence::CallId,
    invocation_context: crate::authority::InvocationContext,
    registry: &Arc<crate::authority::ToolRegistry>,
    authorizer: Option<&Arc<dyn crate::authority::ToolAuthorizer>>,
    evidence_health: &mut crate::evidence::EvidenceHealth,
    mut tool_evidence: Option<&mut ToolEvidenceContext<'_>>,
    hooks: &dyn AgentHooks,
    messages: &[AgentMessage],
    cancel: CancellationToken,
    sink: &Option<Arc<dyn DiagnosticSink>>,
) -> Result<ToolPreflight, AgentError> {
    if cancel.is_cancelled() {
        return Err(AgentError::Cancelled);
    }
    // 1. Resolve one immutable trusted registration (AUT-001). Unknown tools
    //    never reach hook, validation, authorization, or execution.
    let registration = match registry.get(tool_name) {
        Some(r) => r,
        None => {
            observe(
                sink,
                tool_diagnostic(CODE_TOOL_UNKNOWN, tool_name, "unknown tool requested"),
            );
            return Ok(ToolPreflight::Rejected(
                error_text_result(format!("unknown tool: {tool_name}")),
                ToolNotExecutedReason::NotActive,
            ));
        }
    };

    // 2. Non-authoritative before_tool_call hook: deny or continue (AUT-006).
    //    Runs BEFORE schema validation so the hook
    //    observes the proposed call regardless of argument validity; a denial
    //    still yields zero execution.
    let hook_ctx = BeforeToolCallContext {
        tool_call_id: call_id.to_owned(),
        tool_name: tool_name.to_owned(),
        args: args.clone(),
        messages: messages.to_vec(),
    };
    let hook_result = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AgentError::Cancelled),
        result = hooks.before_tool_call(hook_ctx) => result,
    };
    match hook_result {
        BeforeToolCallResult::Continue => {}
        BeforeToolCallResult::Deny { reason } => {
            observe(
                sink,
                tool_diagnostic(
                    CODE_TOOL_EXECUTION_FAILED,
                    tool_name,
                    "tool call denied by hook",
                ),
            );
            return Ok(ToolPreflight::Rejected(
                error_text_result(reason),
                ToolNotExecutedReason::NotActive,
            ));
        }
    }

    // An executable call always has object arguments. Custom adapters and
    // historical messages may lack the provider's final-parse marker.
    if arguments_error.is_some() || !args.is_object() {
        observe(
            sink,
            tool_diagnostic(
                CODE_TOOL_VALIDATION_FAILED,
                tool_name,
                "tool arguments failed final parsing",
            ),
        );
        return Ok(ToolPreflight::Rejected(
            error_text_result("tool arguments failed final parsing".to_owned()),
            ToolNotExecutedReason::InvalidJson,
        ));
    }

    // 3. Validate the FINAL arguments against the registered schema (AUT-002).
    //    The exact validated value is the value authorized and executed: the
    //    SDK normalizer converts a clone (the raw proposal stays with the
    //    hook/evidence path) and the original schema checks the normalized
    //    root. The compile+validate stage runs on the blocking pool under
    //    the registration's generation-owned IR; cancellation discards the
    //    result without claiming a synchronous hard-kill of the engine.
    let args = {
        let registry = Arc::clone(registry);
        let resolved_name = tool_name.to_owned();
        let raw_args = args.clone();
        let validation_task =
            tokio::task::spawn_blocking(move || match registry.get(resolved_name.as_str()) {
                Some(resolved) => resolved.schema_validation().validate(&raw_args),
                None => Err(validation::ValidationError {
                    errors: vec!["tool registration disappeared".to_owned()],
                }),
            });
        let validated = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(AgentError::Cancelled),
            joined = validation_task => joined
                .expect("schema validation worker must not panic"),
        };
        match validated {
            Ok(normalized) => normalized,
            Err(err) => {
                observe(
                    sink,
                    tool_diagnostic(
                        CODE_TOOL_VALIDATION_FAILED,
                        tool_name,
                        "tool arguments failed schema validation",
                    ),
                );
                return Ok(ToolPreflight::Rejected(
                    ToolResult::from_validation_error(err),
                    ToolNotExecutedReason::SchemaValidationFailed,
                ));
            }
        }
    };

    // 4-5. Mandatory trusted authorization against the current evidence-health
    //      snapshot (AUT-003/005). Missing authorizer, authorizer error, denial,
    //      or a stale generation all yield zero executions and a redacted,
    //      controlled outcome whose owning stable code is visible (A08).
    let authorizer = match authorizer {
        Some(a) => a,
        None => {
            observe(
                sink,
                tool_diagnostic(
                    CODE_TOOL_AUTHORIZATION_UNAVAILABLE,
                    tool_name,
                    "no trusted authorizer bound; execution denied",
                ),
            );
            let decision = Authorized::Deny {
                stable_code: "authorization_unavailable".to_owned(),
                redacted_reason: "no trusted authorizer bound; execution denied".to_owned(),
                scope: AuthorizationRejectionScope::Call,
            };
            let authorization_recorded = if let Some(evidence) = &mut tool_evidence {
                emit_tool_authorization_evidence(evidence, evidence_health, registration, &decision)
            } else {
                true
            };
            let result = denial_result(
                "authorization_unavailable",
                "no trusted authorizer bound; execution denied",
            );
            return Ok(if authorization_recorded {
                ToolPreflight::Rejected(result, ToolNotExecutedReason::NotActive)
            } else {
                ToolPreflight::BatchInvalid(result)
            });
        }
    };
    let mut decision = authorize_and_verify(
        authorizer.as_ref(),
        registration,
        &args,
        evidence_health.clone(),
        run_id,
        evidence_turn_id,
        evidence_call_id,
        invocation_context.clone(),
        cancel.clone(),
    )
    .await?;
    if cancel.is_cancelled() {
        return Err(AgentError::Cancelled);
    }
    let mut authorization_recorded = match &mut tool_evidence {
        Some(evidence) => {
            emit_tool_authorization_evidence(evidence, evidence_health, registration, &decision)
        }
        None => true,
    };

    // Recording an Allow can advance the live evidence generation. Rebuild the
    // same authorization request against that live snapshot exactly once, then
    // record and validate the replacement decision before launch.
    if matches!(decision, Authorized::AllowFresh { .. })
        && decision_evidence_generation(&decision) != Some(evidence_health.generation())
    {
        decision = authorize_and_verify(
            authorizer.as_ref(),
            registration,
            &args,
            evidence_health.clone(),
            run_id,
            evidence_turn_id,
            evidence_call_id,
            invocation_context.clone(),
            cancel.clone(),
        )
        .await?;
        if cancel.is_cancelled() {
            return Err(AgentError::Cancelled);
        }
        authorization_recorded = match &mut tool_evidence {
            Some(evidence) => {
                emit_tool_authorization_evidence(evidence, evidence_health, registration, &decision)
            }
            None => true,
        };
    }

    if cancel.is_cancelled() {
        return Err(AgentError::Cancelled);
    }
    if !authorization_recorded {
        return Ok(ToolPreflight::BatchInvalid(denial_result(
            "evidence_incomplete",
            "authorization evidence was incomplete; execution denied",
        )));
    }

    Ok(match &decision {
        Authorized::AllowFresh {
            authorization,
            evidence_health_generation,
        } if *evidence_health_generation == evidence_health.generation() => {
            ToolPreflight::Ready(PreparedToolExecution {
                args: args.clone(),
                authorization: authorization.clone(),
                evidence_health_generation: *evidence_health_generation,
            })
        }
        Authorized::AllowFresh { .. } => {
            observe(
                sink,
                tool_diagnostic(
                    CODE_TOOL_AUTHORIZATION_DENIED,
                    tool_name,
                    "authorization evidence changed before launch",
                ),
            );
            ToolPreflight::BatchInvalid(denial_result(
                "evidence_incomplete",
                "authorization evidence was incomplete; execution denied",
            ))
        }
        Authorized::Deny {
            stable_code,
            redacted_reason,
            scope,
        } => {
            observe(
                sink,
                tool_diagnostic(CODE_TOOL_AUTHORIZATION_DENIED, tool_name, redacted_reason),
            );
            let result = denial_result(stable_code, redacted_reason);
            if *scope == AuthorizationRejectionScope::Batch {
                ToolPreflight::BatchInvalid(result)
            } else {
                ToolPreflight::Rejected(result, ToolNotExecutedReason::NotActive)
            }
        }
    })
}

fn decision_evidence_generation(
    decision: &Authorized,
) -> Option<crate::evidence::EvidenceGeneration> {
    match decision {
        Authorized::AllowFresh {
            evidence_health_generation,
            ..
        } => Some(*evidence_health_generation),
        Authorized::Deny { .. } => None,
    }
}

#[allow(clippy::too_many_arguments)] // private launch boundary over one fully prepared call
async fn execute_prepared_tool(
    call_id: &str,
    tool_name: &str,
    proposed_args: &serde_json::Value,
    prepared: PreparedToolExecution,
    registry: &crate::authority::ToolRegistry,
    hooks: &dyn AgentHooks,
    cancel: CancellationToken,
    sink: &Option<Arc<dyn DiagnosticSink>>,
    updates: mpsc::UnboundedSender<ToolNotification>,
) -> ExecutedTool {
    let registration = registry
        .get(tool_name)
        .expect("a prepared tool retains its immutable registration");

    // 6. Execute: only a current Allow reaches Tool::execute (OUT-003).
    let live_updates = Arc::new(Mutex::new(Some((updates, false))));
    let on_update = {
        let live_updates = live_updates.clone();
        let tool_call_id = call_id.to_owned();
        let tool_name = tool_name.to_owned();
        let args = proposed_args.clone();
        Box::new(move |partial_result| {
            if let Some((updates, sent)) = live_updates.lock().unwrap().as_mut() {
                let event = AgentEvent::ToolExecutionUpdate {
                    tool_call_id: tool_call_id.clone(),
                    tool_name: tool_name.clone(),
                    args: args.clone(),
                    partial_result,
                };
                *sent |= updates
                    .send(ToolNotification::Progress(Box::new(event)))
                    .is_ok();
            }
        })
    };
    let execution = registration
        .implementation
        .execute_authorized(
            call_id,
            prepared.args,
            prepared.authorization,
            cancel.clone(),
            Some(on_update),
        )
        .await;
    // A host may retain the callback. Detach that callback from the run
    // before publishing the tool's completion or polling other hooks.
    let delivery = live_updates.lock().unwrap().take();
    if let Some((updates, true)) = delivery {
        // Progress callbacks can run ahead of their delivery. Await an
        // acknowledgement from the same queue before invoking the after hook.
        let (ack, delivered) = oneshot::channel();
        if updates
            .send(ToolNotification::ProgressDelivered(ack))
            .is_ok()
        {
            let _ = delivered.await;
        }
    }
    match execution {
        Ok(result) => {
            let outcome = if result.is_error {
                crate::evidence::ToolExecutionOutcome::Failed
            } else {
                crate::evidence::ToolExecutionOutcome::Succeeded
            };
            let final_result = apply_after_tool_call(hooks, call_id, tool_name, result).await;
            if final_result.is_error {
                // Lift tool-owned structured failure context from
                // `final_result.diagnostics` into Diagnostics (per-cause code +
                // structured context). The lift reads diagnostics AFTER
                // `after_tool_call`, so a hook `Replace` owns the lifted set. When
                // the tool reported a bare is_error result with no diagnostics,
                // fall back to the generic execution-failed diagnostic so a
                // failure is always observed.
                if final_result.diagnostics.is_empty() {
                    observe(
                        sink,
                        tool_diagnostic(
                            CODE_TOOL_EXECUTION_FAILED,
                            tool_name,
                            "tool returned an error result",
                        ),
                    );
                } else {
                    for tool_diag in &final_result.diagnostics {
                        observe(sink, tool_owned_diagnostic(tool_diag, tool_name));
                    }
                }
            }
            ExecutedTool {
                result: final_result,
                outcome,
                terminal_error: None,
                not_executed: None,
            }
        }
        Err(e) => {
            observe(
                sink,
                tool_diagnostic(
                    CODE_TOOL_EXECUTION_FAILED,
                    tool_name,
                    "tool execution failed",
                ),
            );
            let public_message = e.to_string();
            let outcome = match &e {
                crate::tool::ToolError::ExecutionFailed(_) => {
                    crate::evidence::ToolExecutionOutcome::Failed
                }
                crate::tool::ToolError::Cancelled => {
                    crate::evidence::ToolExecutionOutcome::Cancelled
                }
                crate::tool::ToolError::PartialSideEffect(_) => {
                    crate::evidence::ToolExecutionOutcome::PartialSideEffect
                }
                crate::tool::ToolError::CleanupUnknown(_) => {
                    crate::evidence::ToolExecutionOutcome::CleanupUnknown
                }
            };
            let terminal_error = match e {
                crate::tool::ToolError::ExecutionFailed(_) => None,
                crate::tool::ToolError::Cancelled => Some(AgentError::Cancelled),
                error @ crate::tool::ToolError::PartialSideEffect(_)
                | error @ crate::tool::ToolError::CleanupUnknown(_) => {
                    Some(AgentError::Tool(error))
                }
            };
            let result = error_text_result(match outcome {
                crate::evidence::ToolExecutionOutcome::Cancelled => {
                    "tool execution cancelled".to_owned()
                }
                crate::evidence::ToolExecutionOutcome::PartialSideEffect => {
                    "tool execution ended with a partial side effect".to_owned()
                }
                crate::evidence::ToolExecutionOutcome::CleanupUnknown => {
                    "tool execution cleanup could not be confirmed".to_owned()
                }
                crate::evidence::ToolExecutionOutcome::Failed => public_message,
                crate::evidence::ToolExecutionOutcome::Succeeded => {
                    unreachable!("an error cannot be a successful tool outcome")
                }
            });
            let result = if terminal_error.is_none() {
                apply_after_tool_call(hooks, call_id, tool_name, result).await
            } else {
                result
            };
            ExecutedTool {
                result,
                outcome,
                terminal_error,
                not_executed: None,
            }
        }
    }
}

async fn apply_after_tool_call(
    hooks: &dyn AgentHooks,
    call_id: &str,
    tool_name: &str,
    result: ToolResult,
) -> ToolResult {
    let context = AfterToolCallContext {
        tool_call_id: call_id.to_owned(),
        tool_name: tool_name.to_owned(),
        result: result.clone(),
    };
    match hooks.after_tool_call(context).await {
        AfterToolCallResult::Keep => result,
        AfterToolCallResult::Replace(replacement) => replacement,
    }
}

#[allow(clippy::too_many_arguments)] // sequential compatibility wrapper over preflight + launch
async fn execute_tool(
    call_id: &str,
    tool_name: &str,
    args: &serde_json::Value,
    arguments_error: Option<&str>,
    run_id: crate::evidence::RunId,
    evidence_turn_id: crate::evidence::TurnId,
    evidence_call_id: crate::evidence::CallId,
    invocation_context: crate::authority::InvocationContext,
    registry: &Arc<crate::authority::ToolRegistry>,
    authorizer: Option<&Arc<dyn crate::authority::ToolAuthorizer>>,
    evidence_health: &mut crate::evidence::EvidenceHealth,
    tool_evidence: Option<&mut ToolEvidenceContext<'_>>,
    hooks: &dyn AgentHooks,
    messages: &[AgentMessage],
    cancel: CancellationToken,
    sink: &Option<Arc<dyn DiagnosticSink>>,
    updates: mpsc::UnboundedSender<ToolNotification>,
) -> Result<ExecutedTool, AgentError> {
    let preflight = preflight_tool(
        call_id,
        tool_name,
        args,
        arguments_error,
        run_id,
        evidence_turn_id,
        evidence_call_id,
        invocation_context,
        registry,
        authorizer,
        evidence_health,
        tool_evidence,
        hooks,
        messages,
        cancel.clone(),
        sink,
    )
    .await?;
    if cancel.is_cancelled() {
        return Err(AgentError::Cancelled);
    }
    Ok(match preflight {
        ToolPreflight::Ready(prepared) => {
            execute_prepared_tool(
                call_id, tool_name, args, prepared, registry, hooks, cancel, sink, updates,
            )
            .await
        }
        ToolPreflight::Rejected(result, reason) => ExecutedTool::not_executed(result, reason),
        ToolPreflight::BatchInvalid(result) => {
            ExecutedTool::not_executed(result, ToolNotExecutedReason::InterruptedBeforeExecution)
        }
    })
}

/// A controlled tool error result carrying a single text message (no details).
fn error_text_result(message: String) -> ToolResult {
    ToolResult {
        content: vec![opi_ai::message::OutputContent::Text { text: message }],
        details: None,
        is_error: true,
        terminate: false,
        truncated: false,
        diagnostics: vec![],
    }
}

/// Controlled, secret-free denial outcome. The owning stable code is surfaced
/// in `details` so the authority source is visible without leaking arguments
/// (A08); `redacted_reason` is the model-facing controlled text.
fn denial_result(stable_code: &str, redacted_reason: &str) -> ToolResult {
    ToolResult {
        content: vec![opi_ai::message::OutputContent::Text {
            text: redacted_reason.to_owned(),
        }],
        details: Some(serde_json::json!({ "stable_code": stable_code })),
        is_error: true,
        terminate: false,
        truncated: false,
        diagnostics: vec![],
    }
}

/// Build an error tool-failure diagnostic carrying the tool name in details.
fn tool_diagnostic(code: &'static str, tool_name: &str, message: &str) -> Diagnostic {
    Diagnostic::new(Severity::Error, code, SOURCE_TOOL, message)
        .details(json!({ "tool_name": tool_name }))
}

/// Lift one tool-owned [`ToolDiagnostic`] into a [`Diagnostic`]. The tool-owned
/// code is resolved to its stable `&'static str` via
/// [`crate::diagnostic::resolve_tool_code`], and `tool_name` is merged into the
/// structured context so the record carries both the owning tool and the
/// per-cause fields (path for read/write/edit; command/exit_code/cancelled/
/// timed_out/truncated for bash). [`observe`] records the resulting entry in the
/// optional diagnostic sink; the original structured diagnostic remains on the
/// public tool-completion event.
fn tool_owned_diagnostic(tool_diag: &ToolDiagnostic, tool_name: &str) -> Diagnostic {
    let code = crate::diagnostic::resolve_tool_code(&tool_diag.code);
    let mut context = tool_diag.context.clone();
    if let Some(obj) = context.as_object_mut() {
        obj.insert("tool_name".to_string(), json!(tool_name));
    } else {
        // Non-object context (or null): wrap so tool_name is always present.
        context = json!({ "context": context, "tool_name": tool_name });
    }
    Diagnostic::new(
        Severity::Error,
        code,
        SOURCE_TOOL,
        tool_diag.message.clone(),
    )
    .details(context)
}
