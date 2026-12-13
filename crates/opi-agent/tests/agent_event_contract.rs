//! Observable message and tool event order through the public Agent.

mod common;
#[path = "agent_event_contract/performance.rs"]
mod performance;
#[path = "agent_event_contract/pi_1_6_1.rs"]
mod pi_1_6_1;

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use opi_agent::hooks::{FinishTurnContext, TurnDecision};
use opi_agent::tool::UpdateCallback;
use opi_agent::{
    Agent, AgentError, AgentEvent, AgentHooks, AgentMessage, Tool, ToolDef, ToolError, ToolResult,
};
use opi_ai::message::{AssistantContent, InputContent, Message, OutputContent, UserMessage};
use opi_ai::stream::{AssistantStreamEvent as Event, StopReason};
use opi_ai::test_support::{
    MockProvider, MockResponse, base_assistant, blocks_response, single_route_collection,
};
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

fn mock_agent(provider: MockProvider) -> Agent {
    Agent::for_model(
        Arc::new(single_route_collection(Box::new(provider))),
        "mock:mock-model",
    )
    .unwrap()
}

fn text_stream(text: &str) -> Vec<Event> {
    let mut partial = base_assistant();
    partial.stop_reason = StopReason::Pending;
    let start = Event::Start {
        partial: partial.clone(),
    };
    partial.content.push(AssistantContent::Text {
        text: String::new(),
        signature: None,
    });
    let text_start = Event::TextStart {
        content_index: 0,
        partial: partial.clone(),
    };
    partial.content[0] = AssistantContent::Text {
        text: text.to_owned(),
        signature: None,
    };
    let text_delta = Event::TextDelta {
        content_index: 0,
        delta: text.to_owned(),
        partial: partial.clone(),
    };
    let text_end = Event::TextEnd {
        content_index: 0,
        content: text.to_owned(),
        partial: partial.clone(),
    };
    partial.stop_reason = StopReason::Stop;
    vec![
        start,
        text_start,
        text_delta,
        text_end,
        Event::Done {
            reason: StopReason::Stop,
            message: partial,
        },
    ]
}

fn message_role(message: &AgentMessage) -> &'static str {
    match message {
        AgentMessage::Llm(Message::System(_)) => "system",
        AgentMessage::Llm(Message::User(_)) => "user",
        AgentMessage::Llm(Message::Assistant(_)) => "assistant",
        AgentMessage::Llm(Message::ToolResult(_)) => "toolResult",
        _ => "custom",
    }
}

#[tokio::test]
async fn prompt_and_continue_emit_complete_message_sequences() {
    let mut agent = mock_agent(MockProvider::new(
        "mock",
        vec![text_stream("first"), text_stream("next")],
    ));
    let mut state = agent.state_snapshot();
    state
        .context
        .push(AgentMessage::Llm(Message::User(UserMessage {
            content: vec![InputContent::Text {
                text: "seeded input".into(),
            }],
            timestamp_ms: 1,
        })));
    agent.replace_state(state).unwrap();
    let events = Arc::new(Mutex::new(Vec::new()));
    agent.subscribe(Box::new({
        let events = events.clone();
        move |event| {
            let row = match event {
                AgentEvent::AgentStart => "agent_start".into(),
                AgentEvent::TurnStart => "turn_start".into(),
                AgentEvent::MessageStart { message } => {
                    format!("message_start:{}", message_role(message))
                }
                AgentEvent::MessageEnd { message } => {
                    format!("message_end:{}", message_role(message))
                }
                AgentEvent::MessageUpdate {
                    assistant_event, ..
                } => {
                    let kind = serde_json::to_value(assistant_event).unwrap()["type"]
                        .as_str()
                        .unwrap()
                        .to_owned();
                    format!("message_update:{kind}")
                }
                AgentEvent::TurnEnd { .. } => "turn_end".into(),
                AgentEvent::AgentEnd {
                    messages,
                    new_messages,
                } => {
                    let roles = new_messages.iter().map(message_role).collect::<Vec<_>>();
                    format!("agent_end:{}:{}", messages.len(), roles.join(","))
                }
                _ => return,
            };
            events.lock().unwrap().push(row);
        }
    }));

    agent
        .continue_from_context()
        .await
        .into_execution_result()
        .unwrap();
    assert_eq!(
        events.lock().unwrap().drain(..).collect::<Vec<_>>(),
        [
            "agent_start",
            "turn_start",
            "message_start:assistant",
            "message_update:text_start",
            "message_update:text_delta",
            "message_update:text_end",
            "message_end:assistant",
            "turn_end",
            "agent_end:2:assistant",
        ]
    );
    agent
        .prompt("new input")
        .await
        .into_execution_result()
        .unwrap();
    assert_eq!(
        *events.lock().unwrap(),
        [
            "agent_start",
            "turn_start",
            "message_start:user",
            "message_end:user",
            "message_start:assistant",
            "message_update:text_start",
            "message_update:text_delta",
            "message_update:text_end",
            "message_end:assistant",
            "turn_end",
            "agent_end:4:user,assistant",
        ]
    );
}

struct FailureHook(Arc<Mutex<Vec<&'static str>>>);

impl AgentHooks for FailureHook {
    fn finish_turn<'a>(
        &'a self,
        context: FinishTurnContext<'a>,
        _cancel: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<TurnDecision, AgentError>> + Send + 'a>> {
        Box::pin(async move {
            assert!(matches!(context.message,
                AgentMessage::Llm(Message::Assistant(message)) if message.stop_reason == StopReason::Error
            ));
            self.0.lock().unwrap().push("finish_turn");
            Ok(TurnDecision::Continue)
        })
    }
}

#[tokio::test]
async fn provider_failure_without_start_emits_assistant_pair_and_finishes_turn() {
    let provider = MockProvider::new_with_errors(
        "mock",
        vec![MockResponse::Error(
            opi_ai::provider::ProviderError::AuthFailed(
                opi_ai::provider::ProviderErrorSummary::authentication_rejected(),
            ),
        )],
    );
    let calls = provider.call_log_handle();
    let ordering = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::new(
        Arc::new(single_route_collection(Box::new(provider))),
        Vec::new(),
        None,
        "mock:mock-model".into(),
        None,
        Default::default(),
        Default::default(),
        Box::new(FailureHook(ordering.clone())),
    )
    .unwrap();
    agent.subscribe(Box::new({
        let ordering = ordering.clone();
        move |event| {
            let step = match event {
                AgentEvent::MessageStart { message } if message_role(message) == "assistant" => {
                    "start"
                }
                AgentEvent::MessageEnd { message } if message_role(message) == "assistant" => "end",
                AgentEvent::TurnEnd { tool_results, .. } => {
                    assert!(tool_results.is_empty());
                    "turn_end"
                }
                AgentEvent::AgentEnd { new_messages, .. } => {
                    assert_eq!(
                        new_messages.iter().map(message_role).collect::<Vec<_>>(),
                        ["user", "assistant"]
                    );
                    "agent_end"
                }
                _ => return,
            };
            ordering.lock().unwrap().push(step);
        }
    }));
    let run = agent.prompt("rejected").await;
    assert!(matches!(
        run.error(),
        Some(AgentError::Provider(failure))
            if matches!(failure.provider_error(), opi_ai::provider::ProviderError::AuthFailed(_))
    ));
    assert_eq!(
        *ordering.lock().unwrap(),
        ["start", "end", "finish_turn", "turn_end", "agent_end"]
    );
    assert_eq!(calls.lock().unwrap().len(), 1);
    assert_eq!(agent.messages_snapshot().len(), 1);
}

struct GatedTool {
    name: &'static str,
    gate: Option<Arc<Notify>>,
    ready: Arc<Notify>,
    became_ready: Arc<Mutex<Option<Instant>>>,
    saved_progress: Option<Arc<Mutex<Option<UpdateCallback>>>>,
    mode: opi_agent::ExecutionMode,
}

impl Tool for GatedTool {
    fn definition(&self) -> ToolDef {
        ToolDef {
            name: self.name.to_owned(),
            description: self.name.to_owned(),
            input_schema: json!({
                "type":"object", "properties":{"n":{"type":"integer"}}, "required":["n"]
            }),
            constrained_sampling: None,
        }
    }

    fn execute(
        &self,
        _call_id: &str,
        args: Value,
        _cancel: CancellationToken,
        update: Option<UpdateCallback>,
    ) -> Pin<Box<dyn Future<Output = Result<ToolResult, ToolError>> + Send>> {
        let gate = self.gate.clone();
        let ready = self.ready.clone();
        let became_ready = self.became_ready.clone();
        let saved_progress = self.saved_progress.clone();
        Box::pin(async move {
            if let Some(gate) = gate {
                gate.notified().await;
            }
            let result = ToolResult {
                content: vec![OutputContent::Text {
                    text: args["n"].to_string(),
                }],
                details: None,
                is_error: false,
                terminate: false,
                truncated: false,
                diagnostics: Vec::new(),
            };
            if let Some(saved_progress) = saved_progress {
                let update = update.expect("authorized tools can publish progress");
                update(json!({"phase": "working"}));
                *saved_progress.lock().unwrap() = Some(update);
            }
            *became_ready.lock().unwrap() = Some(Instant::now());
            ready.notify_one();
            Ok(result)
        })
    }

    fn execution_mode(&self) -> opi_agent::ExecutionMode {
        self.mode
    }
}

async fn parallel_notification(wait_for_a_in_b_listener: bool) -> Duration {
    let tool_call = |id: &str, name: &str, n: u32| AssistantContent::ToolCall {
        tool_call: opi_ai::message::ToolCall {
            id: id.to_owned(),
            name: name.to_owned(),
            arguments: json!({"n": n}).to_string(),
            namespace: None,
            signature: None,
            arguments_error: None,
        },
    };
    let provider = MockProvider::new(
        "mock",
        vec![
            blocks_response(vec![tool_call("A", "alpha", 1), tool_call("B", "beta", 2)]),
            text_stream(&"a".repeat(1000)),
        ],
    );
    let calls = provider.call_log_handle();
    let mut agent = mock_agent(provider);
    let release_a = Arc::new(Notify::new());
    let a_ready = Arc::new(Notify::new());
    let a_done = Arc::new(Mutex::new(None));
    let b_done = Arc::new(Mutex::new(None));
    let saved_progress = wait_for_a_in_b_listener.then(|| Arc::new(Mutex::new(None)));
    let alpha = GatedTool {
        name: "alpha",
        gate: Some(release_a.clone()),
        ready: a_ready.clone(),
        became_ready: a_done.clone(),
        saved_progress: None,
        mode: opi_agent::ExecutionMode::Parallel,
    };
    let beta = GatedTool {
        name: "beta",
        gate: None,
        ready: Arc::new(Notify::new()),
        became_ready: b_done.clone(),
        saved_progress: saved_progress.clone(),
        mode: opi_agent::ExecutionMode::Parallel,
    };
    agent
        .set_tools(
            common::registrations_from(vec![Box::new(alpha), Box::new(beta)]),
            common::permissive_authorizer(),
        )
        .unwrap();
    let samples = Arc::new(Mutex::new(None));
    let sequence = Arc::new(Mutex::new(Vec::new()));
    agent.subscribe_async({
        let samples = samples.clone();
        let sequence = sequence.clone();
        move |event, _cancel| {
            let samples = samples.clone();
            let sequence = sequence.clone();
            let release_a = release_a.clone();
            let a_ready = a_ready.clone();
            let a_done = a_done.clone();
            let b_done = b_done.clone();
            async move {
                match event.as_ref() {
                    AgentEvent::ToolExecutionUpdate {
                        tool_call_id,
                        args,
                        partial_result,
                        ..
                    } => {
                        assert_eq!(tool_call_id, "B");
                        assert_eq!(args, &json!({"n": 2}));
                        assert_eq!(partial_result, &json!({"phase": "working"}));
                        sequence.lock().unwrap().push("progress:B".into());
                    }
                    AgentEvent::ToolExecutionEnd { tool_call_id, .. } => {
                        sequence
                            .lock()
                            .unwrap()
                            .push(format!("tool_end:{tool_call_id}"));
                        if tool_call_id == "B" {
                            *samples.lock().unwrap() =
                                Some(b_done.lock().unwrap().unwrap().elapsed());
                            assert!(a_done.lock().unwrap().is_none());
                            release_a.notify_one();
                            if wait_for_a_in_b_listener {
                                a_ready.notified().await;
                            }
                        }
                    }
                    AgentEvent::MessageStart {
                        message: AgentMessage::Llm(Message::ToolResult(result)),
                    } => {
                        sequence
                            .lock()
                            .unwrap()
                            .push(format!("start:{}", result.tool_call_id));
                    }
                    AgentEvent::MessageEnd {
                        message: AgentMessage::Llm(Message::ToolResult(result)),
                    } => {
                        sequence
                            .lock()
                            .unwrap()
                            .push(format!("end:{}", result.tool_call_id));
                    }
                    AgentEvent::TurnEnd { tool_results, .. } if !tool_results.is_empty() => {
                        assert_eq!(
                            tool_results
                                .iter()
                                .map(|result| result.tool_call_id.as_str())
                                .collect::<Vec<_>>(),
                            ["A", "B"]
                        );
                        sequence.lock().unwrap().push("turn_end".into());
                    }
                    _ => {}
                }
            }
        }
    });
    tokio::time::timeout(Duration::from_secs(3), agent.prompt("tools"))
        .await
        .expect("parallel tool futures and their listeners must finish")
        .into_execution_result()
        .unwrap();
    let expected = [
        "tool_end:B",
        "tool_end:A",
        "start:A",
        "end:A",
        "start:B",
        "end:B",
        "turn_end",
    ];
    if let Some(saved_progress) = saved_progress {
        let late = saved_progress.lock().unwrap().take().unwrap();
        late(json!({"phase": "late"}));
        assert_eq!(
            *sequence.lock().unwrap(),
            ["progress:B"]
                .into_iter()
                .chain(expected)
                .collect::<Vec<_>>()
        );
    } else {
        assert_eq!(*sequence.lock().unwrap(), expected);
    }
    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(
        calls[1]
            .context
            .messages()
            .iter()
            .filter_map(|message| {
                if let Message::ToolResult(result) = message {
                    Some(result.tool_call_id.as_str())
                } else {
                    None
                }
            })
            .collect::<Vec<_>>(),
        ["A", "B"]
    );
    samples.lock().unwrap().unwrap()
}

#[tokio::test]
async fn slow_completion_listener_does_not_pause_other_tools() {
    parallel_notification(true).await;
}

#[tokio::test]
async fn sequential_tool_progress_precedes_completion() {
    let provider = MockProvider::new(
        "mock",
        vec![
            opi_ai::test_support::tool_call_response("A", "alpha", r#"{"n":1}"#),
            text_stream("done"),
        ],
    );
    let mut agent = mock_agent(provider);
    let saved_progress = Arc::new(Mutex::new(None));
    agent
        .set_tools(
            common::registrations_from(vec![Box::new(GatedTool {
                name: "alpha",
                gate: None,
                ready: Arc::new(Notify::new()),
                became_ready: Arc::new(Mutex::new(None)),
                saved_progress: Some(saved_progress.clone()),
                mode: opi_agent::ExecutionMode::Sequential,
            })]),
            common::permissive_authorizer(),
        )
        .unwrap();
    let observed = Arc::new(Mutex::new(Vec::new()));
    agent.subscribe(Box::new({
        let observed = observed.clone();
        move |event| {
            let step = match event {
                AgentEvent::ToolExecutionStart { .. } => "start",
                AgentEvent::ToolExecutionUpdate { .. } => "progress",
                AgentEvent::ToolExecutionEnd { .. } => "end",
                _ => return,
            };
            observed.lock().unwrap().push(step);
        }
    }));
    tokio::time::timeout(Duration::from_secs(2), agent.prompt("tool"))
        .await
        .unwrap()
        .into_execution_result()
        .unwrap();
    let late = saved_progress.lock().unwrap().take().unwrap();
    late(json!({"phase": "late"}));
    assert_eq!(*observed.lock().unwrap(), ["start", "progress", "end"]);
}
