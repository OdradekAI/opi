//! Request preparation, external commit, and summary call settlement.

use std::sync::Arc;

use futures_util::StreamExt;
use opi_ai::message::{InputContent, Message};
use opi_ai::provider::Request;
use tokio_util::sync::CancellationToken;

use super::{emit_evidence, preparation_error};
use crate::event::AgentEvent;
use crate::hooks::{
    AgentHooks, PendingPreparationCompaction, PreparationCommit, PreparationCompactionIdentity,
    PreparationEvidence,
};
use crate::loop_types::{AgentError, NextTurnState, validate_next_turn_candidate};
use crate::message::AgentMessage;

pub(super) async fn settle_preparation_calls(
    calls: &mut Vec<opi_ai::StartedChatStream>,
    cancel: &CancellationToken,
) {
    // A cancelled outer select can drop the hook before run_provider_call's
    // cancellation branch executes. Core retains these handles until here.
    // Other hook completion/error paths only stop consuming abandoned calls.
    for mut call in calls.drain(..) {
        if cancel.is_cancelled() {
            let _ = call.abort().await;
        }
    }
}

pub(super) async fn commit_preparation(
    hooks: &dyn AgentHooks,
    collection: &opi_ai::Models,
    candidate: Option<NextTurnState>,
    selected_input: &[AgentMessage],
    cancel: CancellationToken,
    evidence: PreparationEvidence<'_>,
) -> Result<Option<(NextTurnState, PreparationCommit)>, AgentError> {
    if cancel.is_cancelled() {
        return Err(AgentError::Cancelled);
    }
    let Some(candidate) = candidate else {
        return Ok(None);
    };
    validate_next_turn_candidate(collection, &candidate)?;
    if candidate.context.len() < selected_input.len()
        || !candidate.context[candidate.context.len() - selected_input.len()..]
            .iter()
            .zip(selected_input)
            .all(|(actual, selected)| match (actual, selected) {
                (
                    AgentMessage::Llm(Message::User(actual)),
                    AgentMessage::Llm(Message::User(selected)),
                ) => {
                    actual.timestamp_ms == selected.timestamp_ms
                        && actual.content.len() == 1
                        && matches!(
                            (actual.content.first(), selected.content.first()),
                            (Some(InputContent::Text { text: actual }), Some(InputContent::Text { text: selected }))
                                if actual == selected
                        )
                }
                _ => false,
            })
    {
        return Err(AgentError::Hook(
            "initial preparation must preserve selected queue input".to_owned(),
        ));
    }
    hooks.validate_prepared_state(&candidate)?;
    if cancel.is_cancelled() {
        return Err(AgentError::Cancelled);
    }
    let commit = hooks
        .commit_prepared_state(candidate.clone(), cancel, evidence)
        .await?;
    Ok(Some((candidate, commit)))
}

pub(super) fn abandon_preparation(
    sink: &Option<Arc<dyn crate::evidence::EvidenceSink>>,
    identities: &mut crate::evidence::IdentityAllocator,
    health: &mut crate::evidence::EvidenceHealth,
    pending: &mut Vec<PreparationCompactionIdentity>,
    outcome: crate::evidence::CompactionOutcome,
) {
    for identity in pending.drain(..) {
        emit_evidence(
            sink,
            identities,
            health,
            identity.run,
            Some(identity.turn),
            identity.call,
            None,
            crate::evidence::CallKind::Compaction,
            crate::evidence::EvidencePayload::Compaction(
                crate::evidence::CompactionEvidenceFacts::terminal(identity.trigger, outcome),
            ),
        );
    }
}

impl PreparationEvidence<'_> {
    /// Temporarily lend the same run scope to a nested preparation hook.
    pub fn reborrow(&mut self) -> PreparationEvidence<'_> {
        PreparationEvidence {
            provider_calls: self.provider_calls,
            events: self.events,
            sink: self.sink,
            identities: self.identities,
            health: self.health,
            turn: self.turn,
            pending: self.pending,
            uncertain_outcome: self.uncertain_outcome,
        }
    }

    /// Emit an observable lifecycle event through the active public boundary.
    pub async fn emit_event(&self, event: AgentEvent) {
        self.events.emit(event).await;
    }

    /// Start compaction evidence before any summary call or durable mutation.
    pub fn begin_compaction(
        &mut self,
        trigger: crate::evidence::CompactionTrigger,
    ) -> Result<PendingPreparationCompaction, crate::evidence::EvidenceError> {
        if !self.health.is_healthy() {
            return Err(crate::evidence::EvidenceError::Emission {
                detail: "incomplete evidence prohibits compaction start".to_owned(),
            });
        }
        let identity = PreparationCompactionIdentity {
            run: self.identities.run_id(),
            turn: self.turn,
            call: self.identities.next_call(),
            trigger,
        };
        self.emit_record(
            identity.call,
            None,
            crate::evidence::CallKind::Compaction,
            crate::evidence::EvidencePayload::Compaction(
                crate::evidence::CompactionEvidenceFacts::started(trigger),
            ),
        )?;
        self.pending.push(identity.clone());
        Ok(PendingPreparationCompaction { identity })
    }

    /// Settle a tracked compaction exactly once, preserving uncertainty before emission.
    pub fn finish_compaction(
        &mut self,
        pending: PendingPreparationCompaction,
        outcome: crate::evidence::CompactionOutcome,
    ) -> Result<(), crate::evidence::EvidenceError> {
        let Some(index) = self
            .pending
            .iter()
            .position(|identity| identity == &pending.identity)
        else {
            return Err(crate::evidence::EvidenceError::Emission {
                detail: "compaction token does not match an active preparation".to_owned(),
            });
        };
        if pending.identity.run != self.identities.run_id() || pending.identity.turn != self.turn {
            return Err(crate::evidence::EvidenceError::Emission {
                detail: "compaction token belongs to another preparation scope".to_owned(),
            });
        }
        self.pending.remove(index);
        match outcome {
            crate::evidence::CompactionOutcome::CleanupUnknown => {
                *self.uncertain_outcome = Some(crate::evidence::TerminalOutcome::CleanupUnknown);
            }
            crate::evidence::CompactionOutcome::PartialSideEffect
                if !matches!(
                    self.uncertain_outcome,
                    Some(crate::evidence::TerminalOutcome::CleanupUnknown)
                ) =>
            {
                *self.uncertain_outcome = Some(crate::evidence::TerminalOutcome::PartialSideEffect);
            }
            _ => {}
        }
        self.emit_record(
            pending.identity.call,
            None,
            crate::evidence::CallKind::Compaction,
            crate::evidence::EvidencePayload::Compaction(
                crate::evidence::CompactionEvidenceFacts::terminal(
                    pending.identity.trigger,
                    outcome,
                ),
            ),
        )
    }

    /// Execute one real summary call through the registered collection.
    ///
    /// Preparation/authentication precedes the start record; the attempt starts
    /// only after that record is emitted. The terminal route uses actual provider
    /// response facts. The response is returned to policy and is never inserted
    /// into Agent conversation state or treated as a completed task turn.
    /// Dropping the waiter leaves model execution running. Core retains its
    /// handle across hook cancellation so explicit run cancellation can abort
    /// and join the execution, including a source that ignores its token.
    pub async fn run_provider_call(
        &mut self,
        collection: &opi_ai::Models,
        mut request: Request,
        parent: &PendingPreparationCompaction,
        cancel: CancellationToken,
    ) -> Result<opi_ai::message::AssistantMessage, AgentError> {
        if !self.pending.contains(&parent.identity)
            || parent.identity.run != self.identities.run_id()
            || parent.identity.turn != self.turn
        {
            return Err(AgentError::Hook(
                "summary call requires an active compaction in this preparation".to_owned(),
            ));
        }
        if cancel.is_cancelled() {
            return Err(AgentError::Cancelled);
        }
        request.cancel = cancel.clone();
        let requested_spec = request.model.clone();
        let prepared = collection
            .prepare_call(&requested_spec, request)
            .await
            .map_err(preparation_error)?;
        let facts = crate::evidence::ProviderEvidenceFacts::from_prepared(
            &requested_spec,
            prepared.route(),
            prepared.auth_provenance(),
        )
        .map_err(|_| {
            self.health
                .advance_on_failure(crate::evidence::EvidenceFailureCode::Emission);
            AgentError::Hook("prepared summary provenance is invalid".to_owned())
        })?;
        let call = self.identities.next_call();
        self.emit_record(
            call,
            Some(parent.identity.call),
            crate::evidence::CallKind::Provider,
            crate::evidence::EvidencePayload::Provider(facts.clone()),
        )
        .map_err(|_| AgentError::Hook("summary start evidence could not be emitted".to_owned()))?;
        let stream =
            opi_ai::stream::ChatStream::new(prepared.start_attempt().map_err(AgentError::from)?)
                .start();
        let call_index = self.provider_calls.len();
        self.provider_calls.push(stream);
        loop {
            let item = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    let _ = self.provider_calls[call_index].abort().await;
                    self.provider_calls.remove(call_index);
                    return Err(AgentError::Cancelled);
                },
                item = self.provider_calls[call_index].next() => item,
            };
            let Some(item) = item else {
                // ChatStream synthesizes the typed protocol failure on
                // premature EOF, so exhaustion always passes through the Err
                // arm below; this arm is a defensive invariant guard.
                self.provider_calls.remove(call_index);
                return Err(AgentError::ProviderProtocol {
                    detail: opi_ai::provider::ProviderErrorSummary::redacted(),
                });
            };
            let (message, failure) = match item {
                Ok(opi_ai::stream::AssistantStreamEvent::Done { message, .. }) => (message, None),
                // Any failure — in-band terminal, transport/protocol error or
                // premature EOF — arrives as one Err(CallFailure) whose
                // message is the canonical partial.
                Err(failure) => (failure.message().clone(), Some(failure)),
                Ok(_) => continue,
            };
            self.provider_calls.remove(call_index);
            let actual = crate::evidence::ActualRoute::from_reported_provider_model(
                message.provider.clone(),
                message
                    .response_model
                    .as_deref()
                    .unwrap_or(&message.model)
                    .to_owned(),
                crate::evidence::UnknownReason::NotReported,
            )
            .map_err(|_| {
                self.health
                    .advance_on_failure(crate::evidence::EvidenceFailureCode::Emission);
                AgentError::Hook("summary terminal provenance is invalid".to_owned())
            })?;
            self.emit_record(
                call,
                Some(parent.identity.call),
                crate::evidence::CallKind::Provider,
                crate::evidence::EvidencePayload::Provider(facts.with_actual(actual)),
            )
            .map_err(|_| {
                AgentError::Hook("summary terminal evidence could not be emitted".to_owned())
            })?;
            if let Some(failure) = failure {
                let (_, cause) = failure.into_parts();
                return Err(AgentError::from(cause));
            }
            return Ok(message);
        }
    }

    fn emit_record(
        &mut self,
        call: crate::evidence::CallId,
        parent: Option<crate::evidence::CallId>,
        kind: crate::evidence::CallKind,
        payload: crate::evidence::EvidencePayload,
    ) -> Result<(), crate::evidence::EvidenceError> {
        if let Some(sink) = self.sink.as_ref() {
            let record = crate::evidence::EvidenceRecord {
                run: self.identities.run_id(),
                turn: Some(self.turn),
                call,
                parent,
                sequence: self.identities.next_sequence(),
                kind,
                payload,
            };
            if let Err(error) = sink.emit(&record) {
                self.health.advance_on_failure(error.failure_code());
                return Err(error);
            }
        }
        Ok(())
    }
}
