//! Completed-turn decisions and preparation at the next-dispatch boundary.

mod common;

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use opi_agent::event::AgentEvent;
use opi_agent::hooks::{
    AfterToolCallContext, AfterToolCallResult, AgentHooks, FinishTurnContext,
    PrepareNextTurnContext, TurnDecision,
};
use opi_agent::loop_types::{ContinuationError, InferenceConfig, ModelSelection, NextTurnState};
use opi_agent::{Agent, AgentError, AgentLoopConfig, AgentLoopContext, AgentMessage};
use opi_ai::message::{InputContent, Message, UserMessage};
use opi_ai::test_support::{
    MockProvider, single_route_collection, text_response, tool_call_response,
};
use tokio_util::sync::CancellationToken;

enum HookFailure {
    Transform,
    Convert,
}

struct FailHookOnce {
    at: HookFailure,
    pending: AtomicBool,
}

impl AgentHooks for FailHookOnce {
    fn transform_context(
        &self,
        messages: Vec<AgentMessage>,
        _signal: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<AgentMessage>, AgentError>> + Send>> {
        let fail =
            matches!(self.at, HookFailure::Transform) && self.pending.swap(false, Ordering::SeqCst);
        Box::pin(async move {
            if fail {
                Err(AgentError::Hook("transform failed before dispatch".into()))
            } else {
                Ok(messages)
            }
        })
    }

    fn convert_to_llm(&self, messages: &[AgentMessage]) -> Result<Vec<Message>, AgentError> {
        if matches!(self.at, HookFailure::Convert) && self.pending.swap(false, Ordering::SeqCst) {
            Err(AgentError::Hook("conversion failed before dispatch".into()))
        } else {
            Hooks::default().convert_to_llm(messages)
        }
    }
}

struct RequireCredentialsOnce(AtomicBool);

impl opi_ai::auth::AuthResolver for RequireCredentialsOnce {
    fn resolve<'a>(
        &'a self,
    ) -> opi_ai::credential::BoxAuthFuture<
        'a,
        Result<opi_ai::auth::ResolvedAuth, opi_ai::provider::ProviderError>,
    > {
        let missing = self.0.swap(false, Ordering::SeqCst);
        Box::pin(async move {
            if missing {
                Err(opi_ai::provider::ProviderError::CredentialNeeded {
                    provider_id: "mock".into(),
                })
            } else {
                Ok(opi_ai::test_support::resolved_auth())
            }
        })
    }
}

fn public_agent(collection: opi_ai::Models, hooks: Box<dyn AgentHooks>) -> opi_agent::Agent {
    opi_agent::Agent::new(
        Arc::new(collection),
        vec![],
        None,
        "mock:mock-model".into(),
        None,
        InferenceConfig::default(),
        AgentLoopConfig::default(),
        hooks,
    )
    .unwrap()
}

#[tokio::test]
async fn context_continuation_preserves_input_and_prefers_steering() {
    let provider = MockProvider::new(
        "mock",
        vec![
            text_response("first"),
            text_response("second"),
            text_response("third"),
        ],
    );
    let calls = provider.call_log_handle();
    let mut agent = Agent::for_model(
        Arc::new(single_route_collection(Box::new(provider))),
        "mock:mock-model",
    )
    .unwrap();
    assert!(matches!(
        agent.continue_from_context().await.error(),
        Some(AgentError::InvalidContinuation(
            ContinuationError::NoMessages
        ))
    ));
    let mut state = agent.state_snapshot();
    state.context.push(user_message("existing"));
    agent.replace_state(state).unwrap();
    agent
        .continue_from_context()
        .await
        .into_execution_result()
        .unwrap();
    assert!(matches!(
        agent.continue_from_context().await.error(),
        Some(AgentError::InvalidContinuation(
            ContinuationError::AssistantWithoutQueuedInput
        ))
    ));
    agent.follow_up("follow-up".into());
    agent.steer("steering".into());
    agent
        .continue_from_context()
        .await
        .into_execution_result()
        .unwrap();
    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 3);
    assert_eq!(texts(calls[0].context.messages()), ["existing"]);
    assert_eq!(texts(calls[1].context.messages()), ["existing", "steering"]);
    assert_eq!(
        texts(calls[2].context.messages()),
        ["existing", "steering", "follow-up"]
    );
}

#[tokio::test]
async fn context_continuation_accepts_a_tool_result_without_reexecution() {
    let provider = MockProvider::new(
        "mock",
        vec![
            tool_call_response("call", "work", "{}"),
            text_response("first result"),
            text_response("resumed result"),
        ],
    );
    let calls = provider.call_log_handle();
    let count = Arc::new(AtomicUsize::new(0));
    let mut agent = Agent::for_model(
        Arc::new(single_route_collection(Box::new(provider))),
        "mock:mock-model",
    )
    .unwrap();
    agent
        .set_tools(
            common::registrations_from(vec![Box::new(common::RecordingTool::new(
                "work",
                count.clone(),
            ))]),
            common::permissive_authorizer(),
        )
        .unwrap();
    agent
        .prompt("work once")
        .await
        .into_execution_result()
        .unwrap();
    let mut state = agent.state_snapshot();
    assert!(matches!(
        state.context.pop(),
        Some(AgentMessage::Llm(Message::Assistant(_)))
    ));
    assert!(matches!(
        state.context.last(),
        Some(AgentMessage::Llm(Message::ToolResult(_)))
    ));
    agent.replace_state(state).unwrap();
    agent
        .continue_from_context()
        .await
        .into_execution_result()
        .unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 1);
    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 3);
    assert_eq!(texts(calls[2].context.messages()), ["work once"]);
    assert!(
        matches!(calls[2].context.messages().last(), Some(Message::ToolResult(result)) if result.tool_call_id == "call")
    );
}

struct FinishTurnProbe {
    decisions: Mutex<VecDeque<TurnDecision>>,
    observations: Arc<Mutex<Vec<&'static str>>>,
}

impl AgentHooks for FinishTurnProbe {
    fn finish_turn<'a>(
        &'a self,
        ctx: FinishTurnContext<'a>,
        _signal: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<TurnDecision, AgentError>> + Send + 'a>> {
        Box::pin(async move {
            assert!(matches!(
                ctx.message,
                AgentMessage::Llm(Message::Assistant(_))
            ));
            if let Some(expected) = ctx.tool_results.last() {
                assert!(
                    matches!(ctx.state.context.last(), Some(AgentMessage::Llm(Message::ToolResult(actual))) if actual.tool_call_id == expected.tool_call_id)
                );
            }
            self.observations.lock().unwrap().push("finish");
            Ok(self.decisions.lock().unwrap().pop_front().unwrap())
        })
    }
}

#[tokio::test]
async fn finish_turn_observes_committed_tool_results_and_can_continue_without_input() {
    let provider = MockProvider::new(
        "mock",
        vec![
            tool_call_response("call", "work", "{}"),
            text_response("regular continuation"),
            text_response("context-only continuation"),
        ],
    );
    let calls = provider.call_log_handle();
    let observations = Arc::new(Mutex::new(Vec::new()));
    let hooks = FinishTurnProbe {
        decisions: Mutex::new(VecDeque::from([
            TurnDecision::Natural,
            TurnDecision::Continue,
            TurnDecision::Stop,
        ])),
        observations: observations.clone(),
    };
    let sink = Box::new({
        let observations = observations.clone();
        move |event| match event {
            AgentEvent::TurnEnd { .. } => observations.lock().unwrap().push("end"),
            AgentEvent::AgentEnd { .. } => observations.lock().unwrap().push("agent_end"),
            _ => {}
        }
    });
    opi_agent::agent_loop(
        context(provider),
        AgentLoopConfig::default(),
        &hooks,
        sink,
        CancellationToken::new(),
    )
    .await
    .into_execution_result()
    .unwrap();
    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 3);
    assert_eq!(texts(calls[2].context.messages()), ["start"]);
    assert!(matches!(
        calls[2].context.messages().last(),
        Some(Message::Assistant(_))
    ));
    assert_eq!(
        *observations.lock().unwrap(),
        [
            "finish",
            "end",
            "finish",
            "end",
            "finish",
            "end",
            "agent_end"
        ]
    );
}

#[tokio::test]
async fn cancellation_from_turn_end_takes_priority_over_a_finish_stop() {
    let provider = MockProvider::new("mock", vec![text_response("complete")]);
    let calls = provider.call_log_handle();
    let mut ctx = context(provider);
    let queued = Arc::new(Mutex::new(VecDeque::from(["later".to_owned()])));
    ctx.follow_up_queue = Some(queued.clone());
    let observations = Arc::new(Mutex::new(Vec::new()));
    let hooks = FinishTurnProbe {
        decisions: Mutex::new(VecDeque::from([TurnDecision::Stop])),
        observations: observations.clone(),
    };
    let cancel = CancellationToken::new();
    let sink = Box::new({
        let cancel = cancel.clone();
        let observations = observations.clone();
        move |event| match event {
            AgentEvent::TurnEnd { .. } => {
                observations.lock().unwrap().push("end");
                cancel.cancel();
            }
            AgentEvent::AgentEnd { .. } => observations.lock().unwrap().push("agent_end"),
            _ => {}
        }
    });
    let result = opi_agent::agent_loop(ctx, AgentLoopConfig::default(), &hooks, sink, cancel).await;
    assert!(matches!(result.error(), Some(AgentError::Cancelled)));
    assert_eq!(calls.lock().unwrap().len(), 1);
    assert_eq!(
        *observations.lock().unwrap(),
        ["finish", "end", "agent_end"]
    );
    assert_eq!(
        *queued.lock().unwrap(),
        VecDeque::from(["later".to_owned()])
    );
}

#[tokio::test]
async fn terminal_listener_settles_in_order_before_agent_is_idle() {
    let provider = MockProvider::new(
        "mock",
        vec![text_response("first"), text_response("second")],
    );
    let mut agent = Agent::for_model(
        Arc::new(single_route_collection(Box::new(provider))),
        "mock:mock-model",
    )
    .unwrap();
    let control = agent.control_handle();
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let terminals = Arc::new(AtomicUsize::new(0));
    let listener = agent.subscribe_async({
        let entered = entered.clone();
        let release = release.clone();
        move |event, _cancel| {
            let entered = entered.clone();
            let release = release.clone();
            async move {
                if matches!(*event, AgentEvent::AgentEnd { .. }) {
                    entered.notify_one();
                    release.notified().await;
                }
            }
        }
    });
    agent.subscribe(Box::new({
        let terminals = terminals.clone();
        move |event| {
            if matches!(event, AgentEvent::AgentEnd { .. }) {
                terminals.fetch_add(1, Ordering::SeqCst);
            }
        }
    }));
    assert!(!control.is_running());
    let (result, ()) = tokio::join!(agent.prompt("first"), async {
        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .unwrap();
        assert!(control.is_running());
        assert_eq!(terminals.load(Ordering::SeqCst), 0);
        release.notify_one();
    });
    result.into_execution_result().unwrap();
    assert!(!control.is_running());
    assert_eq!(terminals.load(Ordering::SeqCst), 1);
    listener.unsubscribe();
    tokio::time::timeout(Duration::from_secs(5), agent.prompt("second"))
        .await
        .unwrap()
        .into_execution_result()
        .unwrap();
    assert_eq!(terminals.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn cancelling_asynchronous_listener_uses_active_run_token() {
    let provider = MockProvider::new("mock", vec![]);
    let calls = provider.call_log_handle();
    let mut agent = Agent::for_model(
        Arc::new(single_route_collection(Box::new(provider))),
        "mock:mock-model",
    )
    .unwrap();
    let entered = Arc::new(tokio::sync::Notify::new());
    let terminals = Arc::new(AtomicUsize::new(0));
    agent.subscribe_async({
        let entered = entered.clone();
        let terminals = terminals.clone();
        move |event, cancel| {
            let entered = entered.clone();
            let terminals = terminals.clone();
            async move {
                match *event {
                    AgentEvent::TurnStart => {
                        entered.notify_one();
                        cancel.cancelled().await;
                    }
                    AgentEvent::AgentEnd { .. } => {
                        assert!(cancel.is_cancelled());
                        terminals.fetch_add(1, Ordering::SeqCst);
                    }
                    _ => {}
                }
            }
        }
    });
    let run = agent.arm_run();
    let control = agent.control_handle_for_run(&run).unwrap();
    let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(agent.prompt_armed("cancel", run), async {
            entered.notified().await;
            assert!(calls.lock().unwrap().is_empty());
            control.abort();
        })
    })
    .await
    .unwrap();
    assert!(matches!(result.error(), Some(AgentError::Cancelled)));
    assert!(!control.is_running());
    assert_eq!(terminals.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn low_level_observer_consumer_can_read_after_execution() {
    let (events, mut consumer) = tokio::sync::mpsc::unbounded_channel();
    opi_agent::agent_loop(
        context(MockProvider::new("mock", vec![text_response("ready")])),
        AgentLoopConfig::default(),
        &Hooks::default(),
        Box::new(move |event| events.send(event).unwrap()),
        CancellationToken::new(),
    )
    .await
    .into_execution_result()
    .unwrap();
    assert!(matches!(
        consumer.try_recv().unwrap(),
        AgentEvent::AgentStart
    ));
    let remaining = std::iter::from_fn(|| consumer.try_recv().ok()).collect::<Vec<_>>();
    assert!(matches!(
        remaining.last(),
        Some(AgentEvent::AgentEnd { .. })
    ));
}

#[tokio::test]
async fn public_retry_retains_initial_steering_after_hook_failure() {
    for at in [HookFailure::Transform, HookFailure::Convert] {
        let provider = MockProvider::new("mock", vec![text_response("recovered")]);
        let calls = provider.call_log_handle();
        let mut agent = public_agent(
            single_route_collection(Box::new(provider)),
            Box::new(FailHookOnce {
                at,
                pending: AtomicBool::new(true),
            }),
        );
        agent.steer("must keep".into());
        let failed = agent.prompt("start").await;
        assert!(matches!(failed.error(), Some(AgentError::Hook(_))));
        assert!(calls.lock().unwrap().is_empty());
        agent
            .retry_last_turn()
            .await
            .into_execution_result()
            .unwrap();
        assert_eq!(
            texts(calls.lock().unwrap()[0].context.messages()),
            ["start", "must keep"]
        );
    }
}

#[tokio::test]
async fn public_retry_retains_initial_steering_after_auth_preparation_failure() {
    let provider = MockProvider::new("mock", vec![text_response("recovered")]);
    let calls = provider.call_log_handle();
    let mut collection = opi_ai::Models::new();
    collection
        .register_route(
            Box::new(provider),
            Arc::new(RequireCredentialsOnce(AtomicBool::new(true))),
            opi_ai::AuthProvenanceSource::Static,
            opi_ai::CompatMetadata::default(),
        )
        .unwrap();
    let mut agent = public_agent(collection, Box::new(Hooks::default()));
    agent.steer("must keep".into());
    let failed = agent.prompt("start").await;
    let Some(AgentError::Provider(failure)) = failed.error() else {
        panic!(
            "expected the retained provider failure: {:?}",
            failed.error()
        );
    };
    let opi_ai::provider::ProviderError::StreamFailure(preparation) = failure.provider_error()
    else {
        panic!("expected the preparation projection: {failure:?}");
    };
    assert!(matches!(
        preparation.cause(),
        opi_ai::provider::ProviderError::CredentialNeeded { provider_id } if provider_id == "mock"
    ));
    assert!(preparation.message().projection.is_some());
    assert!(calls.lock().unwrap().is_empty());
    agent
        .retry_last_turn()
        .await
        .into_execution_result()
        .unwrap();
    assert_eq!(
        texts(calls.lock().unwrap()[0].context.messages()),
        ["start", "must keep"]
    );
}

#[tokio::test]
async fn public_retry_retains_initial_steering_after_turn_start_cancellation() {
    let provider = MockProvider::new("mock", vec![text_response("recovered")]);
    let calls = provider.call_log_handle();
    let mut agent = public_agent(
        single_route_collection(Box::new(provider)),
        Box::new(Hooks::default()),
    );
    let control = agent.control_handle();
    let cancel_once = AtomicBool::new(true);
    agent.subscribe(Box::new(move |event| {
        if matches!(event, AgentEvent::TurnStart) && cancel_once.swap(false, Ordering::SeqCst) {
            control.abort();
        }
    }));
    agent.steer("must keep".into());
    let failed = agent.prompt("start").await;
    assert!(matches!(failed.error(), Some(AgentError::Cancelled)));
    assert!(calls.lock().unwrap().is_empty());
    agent
        .retry_last_turn()
        .await
        .into_execution_result()
        .unwrap();
    assert_eq!(
        texts(calls.lock().unwrap()[0].context.messages()),
        ["start", "must keep"]
    );
}

#[tokio::test]
async fn public_retry_does_not_requeue_steering_after_a_dispatched_provider_failure() {
    use opi_ai::test_support::MockResponse;
    let provider = MockProvider::new_with_errors(
        "mock",
        vec![
            MockResponse::Error(opi_ai::provider::ProviderError::Timeout),
            MockResponse::Events(text_response("recovered")),
        ],
    );
    let calls = provider.call_log_handle();
    let mut agent = public_agent(
        single_route_collection(Box::new(provider)),
        Box::new(Hooks::default()),
    );
    agent.steer("already sent".into());
    let failed = agent.prompt("start").await;
    assert!(matches!(failed.error(), Some(AgentError::Provider(_))));
    assert_eq!(calls.lock().unwrap().len(), 1);
    assert_eq!(
        texts(calls.lock().unwrap()[0].context.messages()),
        ["start", "already sent"]
    );
    agent
        .retry_last_turn()
        .await
        .into_execution_result()
        .unwrap();
    assert_eq!(
        texts(calls.lock().unwrap()[1].context.messages()),
        ["start"]
    );
}

#[derive(Default)]
struct Hooks {
    stop: bool,
    prepare_calls: AtomicUsize,
    stop_contexts: Mutex<Vec<NextTurnState>>,
    prepare_contexts: Mutex<Vec<PrepareNextTurnContext>>,
    steering_during_prepare: Option<Arc<Mutex<VecDeque<String>>>>,
    queue_observed_empty: Mutex<Vec<bool>>,
    inspected_queue: Option<Arc<Mutex<VecDeque<String>>>>,
    terminate_tools: bool,
}

impl AgentHooks for Hooks {
    fn after_tool_call(
        &self,
        mut ctx: AfterToolCallContext,
    ) -> Pin<Box<dyn Future<Output = AfterToolCallResult> + Send>> {
        ctx.result.terminate = self.terminate_tools;
        Box::pin(async move { AfterToolCallResult::Replace(ctx.result) })
    }
    fn convert_to_llm(&self, messages: &[AgentMessage]) -> Result<Vec<Message>, AgentError> {
        Ok(messages
            .iter()
            .filter_map(|message| match message {
                AgentMessage::Llm(message) => Some(message.clone()),
                _ => None,
            })
            .collect())
    }

    fn finish_turn<'a>(
        &'a self,
        ctx: FinishTurnContext<'a>,
        _: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<TurnDecision, AgentError>> + Send + 'a>> {
        self.stop_contexts.lock().unwrap().push(ctx.state.clone());
        let stop = self.stop;
        Box::pin(async move {
            Ok(if stop {
                TurnDecision::Stop
            } else {
                TurnDecision::Natural
            })
        })
    }

    fn prepare_next_turn(
        &self,
        ctx: PrepareNextTurnContext,
    ) -> Pin<Box<dyn Future<Output = Result<Option<NextTurnState>, AgentError>> + Send>> {
        self.prepare_calls.fetch_add(1, Ordering::SeqCst);
        self.prepare_contexts.lock().unwrap().push(ctx.clone());
        if let Some(queue) = &self.inspected_queue {
            self.queue_observed_empty
                .lock()
                .unwrap()
                .push(queue.lock().unwrap().is_empty());
        }
        if let Some(queue) = &self.steering_during_prepare {
            queue.lock().unwrap().push_back("during preparation".into());
        }
        Box::pin(async move {
            let mut state = ctx.state;
            state.context.push(user_message("prepared"));
            Ok(Some(state))
        })
    }
}

#[tokio::test]
async fn terminating_tool_batch_still_checks_stop_and_delivers_follow_up() {
    let provider = MockProvider::new(
        "mock",
        vec![
            tool_call_response("call", "work", "{}"),
            text_response("done"),
        ],
    );
    let calls = provider.call_log_handle();
    let mut ctx = context(provider);
    ctx.follow_up_queue = Some(Arc::new(Mutex::new(VecDeque::from(["follow-up".into()]))));
    let hooks = Hooks {
        terminate_tools: true,
        ..Hooks::default()
    };
    let result = opi_agent::agent_loop(
        ctx,
        AgentLoopConfig::default(),
        &hooks,
        Box::new(|_| {}),
        CancellationToken::new(),
    )
    .await;
    assert!(result.error().is_none());
    assert_eq!(calls.lock().unwrap().len(), 2);
    assert_eq!(hooks.stop_contexts.lock().unwrap().len(), 2);
    assert!(hooks.prepare_contexts.lock().unwrap()[0].terminate);
    assert_eq!(
        texts(calls.lock().unwrap()[1].context.messages()),
        ["start", "prepared", "follow-up"]
    );
}

fn user_message(text: &str) -> AgentMessage {
    AgentMessage::Llm(Message::User(UserMessage {
        content: vec![InputContent::Text { text: text.into() }],
        timestamp_ms: 0,
    }))
}

fn context(provider: MockProvider) -> AgentLoopContext {
    AgentLoopContext {
        collection: Arc::new(single_route_collection(Box::new(provider))),
        registry: common::test_registry(vec![Box::new(common::RecordingTool::new(
            "work",
            Arc::new(AtomicUsize::new(0)),
        ))]),
        authorizer: Some(common::permissive_authorizer()),
        evidence_health: opi_agent::evidence::EvidenceHealth::healthy(),
        evidence_sink: None,
        state: NextTurnState::new(
            vec![user_message("start")],
            ModelSelection::new("mock", "mock-model"),
            InferenceConfig::default(),
        ),
        system: None,
        steering_queue: None,
        follow_up_queue: None,
        diagnostic_sink: None,
        session_id: None,
    }
}

fn texts(messages: &[Message]) -> Vec<&str> {
    messages
        .iter()
        .filter_map(|message| match message {
            Message::User(message) => match message.content.first() {
                Some(InputContent::Text { text }) => Some(text.as_str()),
                _ => None,
            },
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn initial_steering_is_delivered_before_the_first_provider_request() {
    let provider = MockProvider::new("mock", vec![text_response("done"), text_response("extra")]);
    let calls = provider.call_log_handle();
    let mut ctx = context(provider);
    ctx.steering_queue = Some(Arc::new(Mutex::new(VecDeque::from([
        "initial steering".into()
    ]))));
    let hooks = Hooks {
        stop: true,
        ..Hooks::default()
    };
    let result = opi_agent::agent_loop(
        ctx,
        AgentLoopConfig::default(),
        &hooks,
        Box::new(|_| {}),
        CancellationToken::new(),
    )
    .await;
    assert!(result.error().is_none());
    assert_eq!(
        texts(calls.lock().unwrap()[0].context.messages()),
        ["start", "initial steering"]
    );
    assert_eq!(calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn cancelled_entry_preserves_initial_steering_without_dispatch() {
    let provider = MockProvider::new("mock", vec![]);
    let calls = provider.call_log_handle();
    let mut ctx = context(provider);
    let steering = Arc::new(Mutex::new(VecDeque::from(["initial steering".into()])));
    ctx.steering_queue = Some(steering.clone());
    let cancel = CancellationToken::new();
    cancel.cancel();
    let result = opi_agent::agent_loop(
        ctx,
        AgentLoopConfig::default(),
        &Hooks::default(),
        Box::new(|_| {}),
        cancel,
    )
    .await;
    assert!(matches!(result.error(), Some(AgentError::Cancelled)));
    assert!(calls.lock().unwrap().is_empty());
    assert_eq!(steering.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn completed_turn_count_resets_for_each_loop_invocation() {
    let hooks = Hooks::default();
    for _ in 0..2 {
        let provider = MockProvider::new(
            "mock",
            vec![
                tool_call_response("call", "work", "{}"),
                text_response("done"),
            ],
        );
        let result = opi_agent::agent_loop(
            context(provider),
            AgentLoopConfig::default(),
            &hooks,
            Box::new(|_| {}),
            CancellationToken::new(),
        )
        .await;
        assert!(result.error().is_none());
    }
    let turns: Vec<u64> = hooks
        .prepare_contexts
        .lock()
        .unwrap()
        .iter()
        .map(|ctx| ctx.turn)
        .collect();
    assert_eq!(turns, vec![1, 1]);
}

#[test]
fn absent_quota_serializes_as_not_applicable() {
    use opi_agent::evidence::{Measurement, UnknownReason};
    assert_eq!(
        serde_json::to_value(Measurement::Unknown {
            reason: UnknownReason::NotApplicable
        })
        .unwrap(),
        serde_json::json!({"Unknown": {"reason": "not_applicable"}})
    );
}

#[tokio::test]
async fn natural_completion_does_not_prepare_or_create_another_turn() {
    let provider = MockProvider::new("mock", vec![text_response("done")]);
    let calls = provider.call_log_handle();
    let hooks = Hooks::default();
    let result = opi_agent::agent_loop(
        context(provider),
        AgentLoopConfig::default(),
        &hooks,
        Box::new(|_| {}),
        CancellationToken::new(),
    )
    .await;
    assert!(result.error().is_none(), "{result:?}");
    assert_eq!(calls.lock().unwrap().len(), 1);
    assert_eq!(hooks.prepare_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn terminal_stop_observes_completed_state_and_skips_preparation_and_queues() {
    let provider = MockProvider::new("mock", vec![text_response("done")]);
    let mut ctx = context(provider);
    let follow_up = Arc::new(Mutex::new(VecDeque::from(["queued".into()])));
    ctx.follow_up_queue = Some(follow_up.clone());
    let hooks = Hooks {
        stop: true,
        ..Hooks::default()
    };
    let result = opi_agent::agent_loop(
        ctx,
        AgentLoopConfig::default(),
        &hooks,
        Box::new(|_| {}),
        CancellationToken::new(),
    )
    .await;
    assert!(result.error().is_none(), "{result:?}");
    assert_eq!(hooks.prepare_calls.load(Ordering::SeqCst), 0);
    assert!(matches!(
        hooks.stop_contexts.lock().unwrap()[0].context.as_slice(),
        [
            AgentMessage::Llm(Message::User(_)),
            AgentMessage::Llm(Message::System(declaration)),
            AgentMessage::Llm(Message::Assistant(_)),
        ] if declaration.tools_added.len() == 1 && declaration.tools_added[0].name == "work"
    ));
    assert_eq!(follow_up.lock().unwrap().len(), 1);
    assert_eq!(result.state().context.len(), 3);
}

#[tokio::test]
async fn tool_continuation_has_no_intrinsic_fifty_turn_limit() {
    let mut responses = (0..51)
        .map(|turn| tool_call_response(&format!("call-{turn}"), "work", "{}"))
        .collect::<Vec<_>>();
    responses.push(text_response("done"));
    let provider = MockProvider::new("mock", responses);
    let calls = provider.call_log_handle();
    let hooks = Hooks::default();
    let result = opi_agent::agent_loop(
        context(provider),
        AgentLoopConfig::default(),
        &hooks,
        Box::new(|_| {}),
        CancellationToken::new(),
    )
    .await;
    assert!(result.error().is_none(), "{result:?}");
    assert_eq!(calls.lock().unwrap().len(), 52);
    assert_eq!(hooks.prepare_calls.load(Ordering::SeqCst), 51);
    assert_eq!(
        hooks.prepare_contexts.lock().unwrap().last().unwrap().turn,
        51
    );
}

#[tokio::test]
async fn follow_up_is_selected_before_preparation_and_applied_to_replacement() {
    let provider = MockProvider::new("mock", vec![text_response("first"), text_response("done")]);
    let calls = provider.call_log_handle();
    let mut ctx = context(provider);
    let follow_up = Arc::new(Mutex::new(VecDeque::from(["follow-up".into()])));
    ctx.follow_up_queue = Some(follow_up.clone());
    let hooks = Hooks {
        inspected_queue: Some(follow_up),
        ..Hooks::default()
    };
    let result = opi_agent::agent_loop(
        ctx,
        AgentLoopConfig::default(),
        &hooks,
        Box::new(|_| {}),
        CancellationToken::new(),
    )
    .await;
    assert!(result.error().is_none(), "{result:?}");
    assert_eq!(*hooks.queue_observed_empty.lock().unwrap(), vec![true]);
    assert_eq!(
        texts(calls.lock().unwrap()[1].context.messages()),
        ["start", "prepared", "follow-up"]
    );
}

#[tokio::test]
async fn preparation_picks_up_steering_when_no_message_was_pending() {
    let provider = MockProvider::new(
        "mock",
        vec![
            tool_call_response("call", "work", "{}"),
            text_response("done"),
        ],
    );
    let calls = provider.call_log_handle();
    let mut ctx = context(provider);
    let steering = Arc::new(Mutex::new(VecDeque::new()));
    ctx.steering_queue = Some(steering.clone());
    let hooks = Hooks {
        steering_during_prepare: Some(steering),
        ..Hooks::default()
    };
    let result = opi_agent::agent_loop(
        ctx,
        AgentLoopConfig::default(),
        &hooks,
        Box::new(|_| {}),
        CancellationToken::new(),
    )
    .await;
    assert!(result.error().is_none(), "{result:?}");
    assert_eq!(
        texts(calls.lock().unwrap()[1].context.messages()),
        ["start", "prepared", "during preparation"]
    );
    assert_eq!(hooks.prepare_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn preparation_does_not_dequeue_more_steering_when_one_batch_is_pending() {
    for follow_up_pending in [false, true] {
        let provider = MockProvider::new(
            "mock",
            vec![
                text_response("first"),
                text_response("second"),
                text_response("done"),
            ],
        );
        let calls = provider.call_log_handle();
        let mut ctx = context(provider);
        let steering = Arc::new(Mutex::new(VecDeque::new()));
        ctx.steering_queue = Some(steering.clone());
        let queued = if follow_up_pending {
            let follow_up = Arc::new(Mutex::new(VecDeque::new()));
            ctx.follow_up_queue = Some(follow_up.clone());
            follow_up
        } else {
            steering.clone()
        };
        let hooks = Hooks {
            steering_during_prepare: Some(steering),
            ..Hooks::default()
        };
        let cancel = CancellationToken::new();
        let stop_after_second = cancel.clone();
        let ends = Arc::new(AtomicUsize::new(0));
        let result = opi_agent::agent_loop(
            ctx,
            AgentLoopConfig::default(),
            &hooks,
            Box::new(move |event| {
                if matches!(event, AgentEvent::TurnEnd { .. }) {
                    if ends.fetch_add(1, Ordering::SeqCst) == 0 {
                        queued.lock().unwrap().push_back("earlier input".into());
                    } else {
                        stop_after_second.cancel();
                    }
                }
            }),
            cancel,
        )
        .await;
        assert!(matches!(result.error(), Some(AgentError::Cancelled)));
        assert_eq!(
            texts(calls.lock().unwrap()[1].context.messages()),
            ["start", "prepared", "earlier input"]
        );
        assert_eq!(
            hooks
                .steering_during_prepare
                .as_ref()
                .unwrap()
                .lock()
                .unwrap()
                .len(),
            1
        );
    }
}
