//! Private ownership of independently executing chat calls.

mod delivery;

use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll, ready};

use futures_core::Stream;
use tokio::task::coop;
use tokio::task::{JoinError, JoinHandle};

use crate::message::AssistantMessage;
use crate::provider::{ProviderError, ProviderErrorSummary};
use crate::stream::{AssistantStreamEvent, CallFailure, ProducerSnapshot};
use crate::telemetry::SharedAiRequestObserver;
use crate::types::RequestedRoute;

type Event = Result<AssistantStreamEvent, CallFailure>;
type Outcome = Result<AssistantMessage, CallFailure>;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum TerminalDelivery {
    AfterCleanup,
    ResultAtTerminal,
    EofAtTerminal,
}

/// The consumer of a chat call scheduled on a Tokio runtime.
///
/// Ordinary [`ChatCall`](crate::ChatCall) wraps this consumer from construction;
/// [`ChatCall::start`](crate::ChatCall::start) extracts it without spawning again.
/// [`ChatStream::start`](crate::ChatStream::start) schedules a raw collector.
/// The execution task owns
/// setup, source polling and source release. It progresses without polling
/// this handle. Dropping the handle, stopping iteration or abandoning
/// [`result`](Self::result) does not cancel that task. Retain and cancel the
/// original request's cancellation token to request cancellation; the source
/// must cooperate with that token. [`abort`](Self::abort) explicitly stops and
/// joins this execution task. Runtime shutdown can still stop execution.
///
/// Events retain their order and event-time snapshots. Unread events use an
/// **unbounded queue** so that a retained, unpolled handle cannot block request
/// completion. Memory grows with unread events; consuming them, calling
/// `result`, or dropping this handle releases the backlog. After consumer
/// Drop the task continues polling but discards further events.
/// Request-token cancellation does not retract events already forwarded into this
/// queue: iteration delivers them before the source's cancellation failure.
/// `result` discards those events and waits directly for the outcome. The
/// source's own cancellation priority still applies to its internal queue.
///
/// The underlying call's first-terminal absorption and single final result
/// are preserved, including for calls partially consumed before `start`.
/// A call started by `Models::stream` and its ordinary variants publishes the
/// terminal event and outcome when the first terminal is accepted. Its task
/// drains the source and settles request telemetry in the background. Public
/// EOF and [`result_after_cleanup`](Self::result_after_cleanup) join that work.
/// A deferred fetch also closes public iteration as soon as its first terminal
/// is delivered. Its drain can be joined with `result_after_cleanup`.
/// Provider-owned tasks retain their own cleanup and timeout policies.
///
/// Provider panics use Tokio's panic hook and are resumed when this handle
/// joins the task. Runtime cancellation yields a typed stream failure with
/// the latest produced partial until a terminal outcome is committed.
/// Joining a cancelled tail settles the existing observer with the committed
/// outcome after source release.
pub struct StartedChatStream {
    events: Option<delivery::Receiver>,
    execution: Option<JoinHandle<Outcome>>,
    terminal: Option<Outcome>,
    progress: ProducerSnapshot,
    abort_requested: bool,
    observer: Option<SharedAiRequestObserver>,
    committed_outcome: Option<Arc<OnceLock<Outcome>>>,
    early_result: Option<tokio::sync::oneshot::Receiver<()>>,
    delivery: TerminalDelivery,
    requested_route: Option<Box<RequestedRoute>>,
    cancellation_tail: Option<Arc<AtomicBool>>,
}

impl StartedChatStream {
    pub(crate) fn finished(outcome: Outcome) -> Self {
        Self {
            events: None,
            execution: None,
            terminal: Some(outcome),
            progress: ProducerSnapshot::default(),
            abort_requested: false,
            observer: None,
            committed_outcome: None,
            early_result: None,
            delivery: TerminalDelivery::AfterCleanup,
            requested_route: None,
            cancellation_tail: None,
        }
    }

    pub(crate) fn spawn<S, F, R>(
        source: S,
        finish: F,
        progress: ProducerSnapshot,
        observer: Option<SharedAiRequestObserver>,
    ) -> Self
    where
        S: Stream<Item = Event> + Send + Unpin + 'static,
        F: FnOnce(S) -> R + Send + 'static,
        R: Future<Output = Outcome> + Send,
    {
        Self::spawn_with_delivery(
            source,
            finish,
            progress,
            observer,
            TerminalDelivery::AfterCleanup,
        )
    }

    pub(crate) fn spawn_with_delivery<S, F, R>(
        mut source: S,
        finish: F,
        progress: ProducerSnapshot,
        observer: Option<SharedAiRequestObserver>,
        delivery: TerminalDelivery,
    ) -> Self
    where
        S: Stream<Item = Event> + Send + Unpin + 'static,
        F: FnOnce(S) -> R + Send + 'static,
        R: Future<Output = Outcome> + Send,
    {
        let (tx, events) = delivery::channel();
        let (committed_outcome, mut notify, early_result) = match delivery {
            TerminalDelivery::AfterCleanup => (None, None, None),
            TerminalDelivery::ResultAtTerminal | TerminalDelivery::EofAtTerminal => {
                let (send, receive) = tokio::sync::oneshot::channel();
                (Some(Arc::new(OnceLock::new())), Some(send), Some(receive))
            }
        };
        let commit = committed_outcome.clone();
        let execution = tokio::spawn(async move {
            let mut delivery_owes_budget = false;
            let terminal = poll_fn(|cx| {
                if delivery_owes_budget {
                    ready!(coop::poll_proceed(cx)).made_progress();
                    delivery_owes_budget = false;
                }
                loop {
                    let Some(event) = ready!(Pin::new(&mut source).poll_next(cx)) else {
                        return Poll::Ready(None);
                    };
                    if event
                        .as_ref()
                        .map_or(true, AssistantStreamEvent::is_terminal)
                    {
                        let early = commit.as_ref().and_then(|committed| match &event {
                            Ok(AssistantStreamEvent::Done { message, .. }) => {
                                Some((committed, Ok(message.clone())))
                            }
                            Err(failure) => Some((committed, Err(failure.clone()))),
                            _ => None,
                        });
                        if let Some((committed, outcome)) = early {
                            // Publish only after freezing the outcome for abort and result.
                            committed.get_or_init(|| outcome);
                            tx.send(event);
                            if let Some(notify) = notify.take() {
                                let _ = notify.send(());
                            }
                            return Poll::Ready(None);
                        }
                        return Poll::Ready(Some(event));
                    }
                    if !tx.is_closed() {
                        tx.send(event);
                    }
                    // Charge each forwarded event even for a custom source that
                    // never yields. Waiting for source readiness uses no budget.
                    match coop::poll_proceed(cx) {
                        Poll::Ready(budget) => budget.made_progress(),
                        Poll::Pending => {
                            delivery_owes_budget = true;
                            return Poll::Pending;
                        }
                    }
                }
            })
            .await;
            if delivery == TerminalDelivery::EofAtTerminal && notify.is_none() {
                // Give the woken consumer a turn before polling a ready tail
                // or synchronously settling the deferred poll observer.
                tokio::task::yield_now().await;
            }
            // Reuse the source's terminal cache, including after a terminal
            // was consumed before start(). Completion waits for source release.
            let outcome = finish(source).await;
            if let Some(event) = terminal {
                tx.send(event);
            }
            outcome
        });
        Self {
            events: Some(events),
            execution: Some(execution),
            terminal: None,
            progress,
            abort_requested: false,
            observer,
            committed_outcome,
            early_result,
            delivery,
            requested_route: None,
            cancellation_tail: None,
        }
    }

    pub(crate) fn with_attempt_context(
        mut self,
        requested_route: Option<RequestedRoute>,
        cancellation_tail: Option<Arc<AtomicBool>>,
    ) -> Self {
        self.requested_route = requested_route.map(Box::new);
        self.cancellation_tail = cancellation_tail;
        self
    }

    /// Whether a prepared adapter has installed a cancellation-aware source.
    ///
    /// After cancelling the request token, a consumer may drain this source to
    /// preserve its cancelled terminal and any display block closures. Use
    /// [abort](Self::abort) when the source has not opted into cooperative shutdown.
    pub fn can_drain_cancellation(&self) -> bool {
        self.cancellation_tail
            .as_ref()
            .is_some_and(|ready| ready.load(Ordering::Acquire))
    }

    /// Stop retaining events and await the execution's one final outcome.
    ///
    /// For ordinary Models calls and deferred fetches, returns once the first
    /// terminal is accepted.
    /// The execution continues through source cleanup and telemetry settlement.
    /// Both result methods release queued events on first poll. Dropping the
    /// waiter leaves the execution running.
    pub async fn result(mut self) -> Outcome {
        self.events.take();
        if self.execution.is_some()
            && let Some(ready) = self.early_result.take()
            && ready.await.is_ok()
        {
            return self
                .committed_outcome
                .as_deref()
                .and_then(OnceLock::get)
                .expect("result notification follows terminal commit")
                .clone();
        }
        self.result_after_cleanup().await
    }

    /// Await the final outcome after joining this execution's source cleanup
    /// and telemetry settlement. Provider-owned tasks have their own lifecycle.
    pub async fn result_after_cleanup(mut self) -> Outcome {
        self.events.take();
        match self.execution.take() {
            Some(task) => self.finish_join(task.await, false),
            None => self.terminal.take().expect("observed execution outcome"),
        }
    }

    /// Explicitly abort the execution task and wait for its source to be dropped.
    ///
    /// On first poll, releases buffered events and requests task abortion.
    /// If execution has already finished (or finishes before abortion takes
    /// effect), returns its original outcome. An accepted ordinary or deferred
    /// terminal survives abortion of the tail.
    /// Before a terminal is accepted, returns cancellation with the latest
    /// partial observed by this execution, including unread events.
    /// Source panics are resumed when joining the task.
    ///
    /// This does not cancel the original request token. Cancel that token too
    /// when other work shares the request. Awaiting this method joins this
    /// execution task only; independently spawned provider tasks and session
    /// resources retain their own cleanup contracts. A source that blocks
    /// inside a poll must yield before Tokio can abort it. When Tokio confirms
    /// cancellation, the join settles the existing observer with the returned
    /// outcome.
    ///
    /// The handle retains the task while waiting. Dropping this future after
    /// its first poll does not undo the abort request. Use `abort` again or
    /// `result_after_cleanup` to join the task through the same handle.
    /// Dropping this future before first poll requests no abortion.
    pub async fn abort(&mut self) -> Outcome {
        self.events.take();
        if let Some(task) = &mut self.execution {
            if !task.is_finished() {
                self.abort_requested = true;
                task.abort();
            }
            let joined = task.await;
            self.execution.take();
            self.terminal = Some(self.finish_join(joined, true));
        }
        self.terminal.clone().expect("observed execution outcome")
    }

    fn finish_join(&mut self, joined: Result<Outcome, JoinError>, aborting: bool) -> Outcome {
        let committed = self.committed_outcome.take();
        let committed = committed.as_deref().and_then(OnceLock::get);
        let observer = self.observer.take();
        let outcome = match joined {
            Ok(outcome) => return outcome,
            Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
            Err(_) => match committed {
                Some(outcome) => outcome.clone(),
                None => {
                    let cause = if self.abort_requested {
                        ProviderError::Cancelled
                    } else {
                        ProviderError::StreamError(ProviderErrorSummary::attested_static(
                            "chat execution task stopped before completion",
                        ))
                    };
                    let cause = self.progress.failure(cause);
                    Err(match &self.requested_route {
                        Some(route) => CallFailure::from_requested_route(route, cause),
                        None => CallFailure::from_partial(None, cause),
                    })
                }
            },
        };
        if let Some(observer) = observer
            && (aborting || self.abort_requested || committed.is_some())
        {
            let message = outcome.as_ref().unwrap_or_else(|failure| failure.message());
            observer.finish(Some(message));
        }
        outcome
    }
}

impl Stream for StartedChatStream {
    type Item = Event;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Event>> {
        let this = self.get_mut();
        if this.terminal.is_some() {
            return Poll::Ready(None);
        }
        if let Some(events) = &mut this.events {
            let delivery = events.poll_recv(cx);
            match &delivery {
                Poll::Pending => return delivery,
                Poll::Ready(Some(event)) => {
                    match event {
                        Ok(AssistantStreamEvent::Done { message, .. }) => {
                            this.events.take();
                            if this.delivery != TerminalDelivery::ResultAtTerminal {
                                this.terminal = Some(Ok(message.clone()));
                            }
                        }
                        Err(failure) => {
                            this.events.take();
                            if this.delivery != TerminalDelivery::ResultAtTerminal {
                                this.terminal = Some(Err(failure.clone()));
                            }
                        }
                        _ => {}
                    }
                    return delivery;
                }
                Poll::Ready(None) => {
                    this.events.take();
                }
            }
        }
        let task = this.execution.as_mut().expect("active execution");
        let Poll::Ready(joined) = Pin::new(task).poll(cx) else {
            return Poll::Pending;
        };
        this.execution.take();
        let interrupted_before_terminal = joined.is_err()
            && this
                .committed_outcome
                .as_deref()
                .and_then(OnceLock::get)
                .is_none();
        let outcome = this.finish_join(joined, false);
        let event = match (&outcome, interrupted_before_terminal) {
            (Err(failure), true) => Some(Err(failure.clone())),
            _ => None,
        };
        this.terminal = Some(outcome);
        Poll::Ready(event)
    }
}
