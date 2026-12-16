//! Public release consumer shared by the direct SDK and Agent replay lanes.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use opi_agent::hooks::{FinishTurnContext, PrepareNextTurnContext, TurnDecision};
use opi_agent::loop_types::{InferenceConfig, ModelSelection, NextTurnState};
use opi_agent::tool::UpdateCallback;
use opi_agent::{
    Agent, AgentError, AgentEvent, AgentHooks, AgentLoopConfig, AgentMessage, AgentRequestOptions,
    Tool, ToolDef, ToolError, ToolResult,
};
use opi_ai::context::calculate_context_tokens;
use opi_ai::http::HttpClient;
use opi_ai::message::{AssistantMessage, Message, content_text};
use opi_ai::provider::CacheRetention;
use opi_ai::retry::RetryConfig;
use opi_ai::stream::{AssistantStreamEvent, StopReason};
use opi_ai::transcript::{Context, get_current_tools, normalize_context};
use opi_ai::{ModelInfo, RequestCallbacks};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio_util::sync::CancellationToken;

#[path = "../../../../../crates/opi-agent/tests/common/mod.rs"]
mod common;
#[path = "../../../../../crates/opi-ai/tests/external_sdk/paired_context_estimate.rs"]
mod context_cases;
#[path = "../../../../../crates/opi-ai/tests/external_sdk/chat_requests.rs"]
mod fixtures;
#[path = "../../../../../crates/opi-ai/tests/external_sdk/paired_overflow.rs"]
mod overflow_cases;

#[derive(Default)]
struct Observation {
    steps: Vec<String>,
    estimates: Vec<Value>,
    finishes: Vec<Value>,
    terminals: Vec<Value>,
    payloads: Vec<Value>,
}

impl Observation {
    fn push(trace: &Mutex<Self>, step: impl Into<String>) {
        trace.lock().unwrap().steps.push(step.into());
    }
}

struct RecoveryHooks {
    trace: Arc<Mutex<Observation>>,
    model: ModelInfo,
    desired: u64,
    mode: String,
    compacted: Vec<AgentMessage>,
    tail: AgentMessage,
    cancel_prepare: bool,
}

fn history(messages: &[AgentMessage]) -> Vec<Value> {
    messages
        .iter()
        .map(|message| match message {
            AgentMessage::Llm(Message::Assistant(message)) => json!([
                "assistant",
                fixtures::message_text(message),
                message.stop_reason.as_str(),
                calculate_context_tokens(&message.usage),
            ]),
            AgentMessage::Llm(Message::System(message)) => json!(["system", message.content]),
            AgentMessage::Llm(Message::User(message)) => {
                json!(["user", content_text(&message.content)])
            }
            AgentMessage::Llm(Message::ToolResult(message)) => {
                json!([
                    "toolResult",
                    opi_ai::message::output_content_text(&message.content)
                ])
            }
            _ => panic!("expected a canonical history message"),
        })
        .collect()
}

fn classify(message: &AssistantMessage, model: &ModelInfo, desired: u64) -> Value {
    let mut verdict =
        overflow_cases::decide(message, Some(model.capabilities.context_window), desired);
    let usage = &message.usage;
    let wire = message.wire.map(|wire| wire.as_str());
    verdict.as_object_mut().unwrap().extend(json!({
        "stop":message.stop_reason.as_str(), "total":calculate_context_tokens(usage),
        "usage":[usage.input_tokens,usage.output_tokens,usage.cache_read_tokens,usage.cache_write_tokens],
        "reported":usage.is_reported(), "provider":message.provider, "model":message.model,
        "api":wire, "text":fixtures::message_text(message),
    }).as_object().unwrap().clone());
    verdict
}

impl AgentHooks for RecoveryHooks {
    fn transform_context(
        &self,
        messages: Vec<AgentMessage>,
        _: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<AgentMessage>, AgentError>> + Send>> {
        let projected = self.convert_to_llm(&messages).unwrap();
        let transcript = normalize_context(Context {
            messages: projected,
            ..Context::default()
        })
        .unwrap();
        let mut trace = self.trace.lock().unwrap();
        trace.estimates.push(context_cases::estimate(&transcript));
        trace.steps.push("estimate".into());
        Box::pin(async { Ok(messages) })
    }

    fn finish_turn<'a>(
        &'a self,
        turn: FinishTurnContext<'a>,
        _: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<TurnDecision, AgentError>> + Send + 'a>> {
        let AgentMessage::Llm(Message::Assistant(message)) = turn.message else {
            panic!("expected an assistant terminal");
        };
        let verdict = classify(message, &self.model, self.desired);
        let mut trace = self.trace.lock().unwrap();
        trace
            .steps
            .push(format!("finish:{}", message.stop_reason.as_str()));
        let count = trace.finishes.len() + 1;
        let observe_continue =
            message.stop_reason == StopReason::Error && verdict["withoutWindow"] == true;
        let recover = self.mode == "turn" && count == 1 && verdict["recoverable"] == true;
        let refresh = self.mode == "refresh" && count < 3;
        trace
            .finishes
            .push(json!({"verdict":verdict,"history":history(&turn.state.context)}));
        let decision = if observe_continue || recover || refresh {
            TurnDecision::Continue
        } else {
            TurnDecision::Stop
        };
        Box::pin(async move { Ok(decision) })
    }

    fn prepare_next_turn_transaction<'a>(
        &'a self,
        turn: PrepareNextTurnContext,
        cancel: CancellationToken,
        _: opi_agent::hooks::PreparationEvidence<'a>,
    ) -> Pin<Box<dyn Future<Output = Result<Option<NextTurnState>, AgentError>> + Send + 'a>> {
        let mut trace = self.trace.lock().unwrap();
        trace.steps.push("prepare".into());
        let mut state = turn.state;
        if trace.finishes.len() == 1 {
            state.context.clone_from(&self.compacted);
        } else {
            state.context.push(self.tail.clone());
        }
        let cancel_prepare = self.cancel_prepare;
        Box::pin(async move {
            if cancel_prepare {
                cancel.cancel();
                return Err(AgentError::Cancelled);
            }
            Ok(Some(state))
        })
    }
}

struct UnusedTool(ToolDef);

impl Tool for UnusedTool {
    fn definition(&self) -> ToolDef {
        self.0.clone()
    }

    fn execute(
        &self,
        _: &str,
        _: Value,
        _: CancellationToken,
        _: Option<UpdateCallback>,
    ) -> Pin<Box<dyn Future<Output = Result<ToolResult, ToolError>> + Send>> {
        panic!("the anchor fixture must not execute a tool")
    }
}

fn canonical(history: &str, fixture: &Value) -> Vec<AgentMessage> {
    normalize_context(context_cases::context(history, fixture))
        .unwrap()
        .messages()
        .iter()
        .cloned()
        .map(AgentMessage::Llm)
        .collect()
}

async fn control(peer: &str, path: &str) {
    let address = peer.strip_prefix("http://").unwrap();
    let mut socket = TcpStream::connect(address).await.unwrap();
    let request = format!("GET {path} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n");
    socket.write_all(request.as_bytes()).await.unwrap();
    let mut status_line = String::new();
    BufReader::new(socket)
        .read_line(&mut status_line)
        .await
        .unwrap();
    assert!(status_line.contains(" 204 "), "{path}: {status_line}");
}

fn record_event(
    event: &AgentEvent,
    trace: &Mutex<Observation>,
    model: &ModelInfo,
    desired: u64,
) -> bool {
    if let AgentEvent::MessageUpdate {
        assistant_event, ..
    } = event
    {
        let event_type = serde_json::to_value(assistant_event).unwrap();
        Observation::push(
            trace,
            format!("update:{}", event_type["type"].as_str().unwrap()),
        );
        return matches!(
            assistant_event.as_ref(),
            AssistantStreamEvent::TextDelta { .. }
        );
    }
    let mut trace = trace.lock().unwrap();
    let step = match event {
        AgentEvent::AgentStart => "agent_start",
        AgentEvent::AgentEnd { .. } => "agent_end",
        AgentEvent::TurnStart => "turn_start",
        AgentEvent::TurnEnd {
            message: AgentMessage::Llm(Message::Assistant(message)),
            ..
        } => {
            trace.terminals.push(classify(message, model, desired));
            "turn_end"
        }
        AgentEvent::MessageStart { .. } => "message_start",
        AgentEvent::MessageEnd { .. } => "message_end",
        AgentEvent::AutoRetryStart { .. } => "auto_retry_start",
        AgentEvent::AutoRetryEnd { .. } => "auto_retry_end",
        _ => panic!("unexpected event in a tool-free turn: {event:?}"),
    };
    trace.steps.push(step.into());
    false
}

async fn run_case(test: &Value, fixture: &Value, peer: &str, client: &Arc<HttpClient>) -> Value {
    let id = test["id"].as_str().unwrap();
    let provider = test["provider"].as_str().unwrap();
    let context = &fixture["context"];
    let (model, models) =
        overflow_cases::model_and_registry(test, &fixture["routes"], peer, client);
    let max_tokens = test["maxTokens"].as_u64();
    let desired = max_tokens.unwrap_or(model.capabilities.max_output_tokens);
    let initial = canonical(test["history"].as_str().unwrap(), context);
    let mut compacted = canonical(fixture["compacted"].as_str().unwrap(), context);
    *compacted.last_mut().unwrap() = initial.last().unwrap().clone();
    let tail = AgentMessage::Llm(context_cases::message("tail", context));
    let trace = Arc::new(Mutex::new(Observation::default()));
    let tools = get_current_tools(
        &initial
            .iter()
            .filter_map(|msg| {
                let AgentMessage::Llm(value) = msg else {
                    return None;
                };
                Some(value.clone())
            })
            .collect::<Vec<_>>(),
    );
    let registrations = common::registrations_from(
        tools
            .into_iter()
            .map(|def| Box::new(UnusedTool(def)) as Box<dyn Tool>)
            .collect(),
    );
    let inference = InferenceConfig {
        max_tokens,
        ..Default::default()
    };
    let selection = ModelSelection::new(provider, model.id.clone());
    let config = AgentLoopConfig {
        retry: test["retries"].as_u64().map(|max| RetryConfig {
            max_attempts: max.try_into().unwrap(),
            ..Default::default()
        }),
    };
    let mut agent = Agent::new(
        Arc::new(models),
        registrations,
        Some(common::permissive_authorizer()),
        selection.to_spec(),
        None,
        inference.clone(),
        config,
        Box::new(RecoveryHooks {
            trace: trace.clone(),
            model: model.clone(),
            desired,
            mode: test["mode"].as_str().unwrap().into(),
            compacted: compacted.clone(),
            tail,
            cancel_prepare: test["cancelPrepare"] == true,
        }),
    )
    .unwrap();
    agent
        .replace_state(NextTurnState::new(
            initial.clone(),
            selection.clone(),
            inference.clone(),
        ))
        .unwrap();

    let cancel_at = test["cancel"].as_str().unwrap_or("").to_owned();
    let cancel = agent.cancel_token();
    let control_task = Arc::new(Mutex::new(None));
    let mut options = AgentRequestOptions::default();
    options.cache_retention = CacheRetention::Disabled;
    options.timeout = Some(Duration::from_secs(10));
    options.callbacks = RequestCallbacks::new()
        .with_on_payload(Arc::new({
            let (trace, cancel, control_task) =
                (trace.clone(), cancel.clone(), control_task.clone());
            let headers = cancel_at == "headers";
            let peer = peer.to_owned();
            let path = format!("/sent/{id}");
            move |body| {
                let mut row = trace.lock().unwrap();
                row.steps.push("payload".into());
                row.payloads.push(body.clone());
                if headers {
                    let (trace, cancel, peer, path) =
                        (trace.clone(), cancel.clone(), peer.clone(), path.clone());
                    *control_task.lock().unwrap() = Some(tokio::spawn(async move {
                        control(&peer, &path).await;
                        Observation::push(&trace, "cancel:headers");
                        cancel.cancel();
                    }));
                }
                Ok(None)
            }
        }))
        .with_on_response(Arc::new({
            let (trace, cancel) = (trace.clone(), cancel.clone());
            let abort = cancel_at == "response";
            move |status, _| {
                Observation::push(&trace, format!("response:{status}"));
                if abort {
                    Observation::push(&trace, "cancel:response");
                    cancel.cancel();
                }
                Ok(())
            }
        }))
        .with_on_raw(Arc::new({
            let (trace, cancel) = (trace.clone(), cancel.clone());
            let abort = cancel_at == "trailer";
            move |raw| {
                if abort && raw["opi_fixture_barrier"] == true {
                    Observation::push(&trace, "cancel:trailer");
                    cancel.cancel();
                }
                Ok(())
            }
        }));
    agent.set_request_options(options);
    let _sub = agent.subscribe_async({
        let trace = trace.clone();
        let peer = peer.to_owned();
        let path = format!("/ack/{id}");
        move |event, cancel| {
            let delta = record_event(&event, &trace, &model, desired);
            let (trace, peer, path) = (trace.clone(), peer.clone(), path.clone());
            let ack = delta && cancel_at == "trailer";
            let abort = delta && cancel_at == "delta";
            async move {
                if ack {
                    control(&peer, &path).await;
                }
                if abort {
                    Observation::push(&trace, "cancel:delta");
                    cancel.cancel();
                }
            }
        }
    });
    let mut runs = Vec::new();
    let mut result_contexts = Vec::new();
    let mut outcomes = Vec::new();
    let mut run = agent.continue_from_context().await;
    let task = control_task.lock().unwrap().take();
    if let Some(task) = task {
        task.await.unwrap();
    }
    loop {
        Observation::push(&trace, "settled");
        runs.push(history(&agent.messages_snapshot()));
        result_contexts.push(history(run.messages()));
        outcomes.push(match run.error() {
            Some(AgentError::Cancelled) => "aborted",
            Some(_) => "error",
            None => "ok",
        });
        let restart = {
            let trace = trace.lock().unwrap();
            let first = &trace.finishes[0]["verdict"];
            runs.len() == 1
                && test["mode"] == "restart"
                && first["stop"] == "error"
                && first["withoutWindow"] == true
        };
        if !restart {
            break;
        }
        Observation::push(&trace, "replace");
        agent
            .replace_state(NextTurnState::new(
                compacted.clone(),
                selection.clone(),
                inference.clone(),
            ))
            .unwrap();
        run = agent.continue_from_context().await;
    }
    let row = trace.lock().unwrap();
    json!({"id":id,"initial":history(&initial),"steps":row.steps,"finishes":row.finishes,"estimates":row.estimates,
        "terminals":row.terminals,"payloads":row.payloads,"runs":runs,"resultContexts":result_contexts,"outcomes":outcomes})
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [suite, fixture, peer] = args.as_slice() else {
        panic!("expected suite, fixture, loopback origin");
    };
    let url = url::Url::parse(peer).unwrap();
    assert_eq!(url.host_str(), Some("127.0.0.1"));
    assert_eq!(url.scheme(), "http");
    assert_eq!(url.origin().ascii_serialization(), *peer);
    let fixture: Value = serde_json::from_slice(&std::fs::read(fixture).unwrap()).unwrap();
    let result = match suite.as_str() {
        "context" => context_cases::observe_fixture(&fixture, peer).await,
        "overflow" => overflow_cases::observe_fixture(&fixture, peer).await,
        "agent" => {
            let client = Arc::new(HttpClient::new());
            let mut rows = Vec::new();
            for test in fixture["cases"].as_array().unwrap() {
                rows.push(run_case(test, &fixture, peer, &client).await);
            }
            json!({"rows":rows})
        }
        _ => panic!("unknown suite {suite}"),
    };
    println!("{result}");
}
