//! Standalone, release-linked consumer for the public Models and Agent calls.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use opi_agent::authority::{
    AuthorizationDecision, AuthorizationError, ToolAuthorizationRequest, ToolAuthorizer,
};
use opi_agent::hooks::{FinishTurnContext, TurnDecision};
use opi_agent::loop_types::InferenceConfig;
use opi_agent::{
    Agent, AgentError, AgentEvent, AgentHooks, AgentMessage, AgentRequestOptions, Tool, ToolError,
    ToolResult,
};
use opi_ai::constrained_sampling::ConstrainedSampling;
use opi_ai::message::{
    AssistantContent, AssistantMessage, InputContent, Message, OutputContent, ToolCall, ToolDef,
    UserMessage, finalize_tool_arguments, output_content_text, parse_streaming_json,
};
use opi_ai::model_info::{
    ModelInfo, OpenAiCodexResponsesCompat, OpenAiResponsesCompat, OpenAiResponsesSourceCompat,
    WireCompat,
};
use opi_ai::provider::{CacheRetention, Request, TransportPreference};
use opi_ai::stream::{AssistantStreamEvent, StopReason, ToolCallDeltaPartial};
use opi_ai::streaming_json::ToolCallArgumentsStream;
use opi_ai::test_support::faux::{
    FauxOptions, FauxProvider, FauxResponse, faux_assistant_message, faux_text, faux_tool_call,
};
use opi_ai::transcript::{Context, normalize_context};
use opi_ai::{ApiId, Models, RequestCallbacks, SimpleOptions};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio_util::sync::CancellationToken;

#[allow(dead_code)]
#[path = "../../../../../crates/opi-agent/tests/common/mod.rs"]
mod common;
#[path = "../../../../../crates/opi-ai/tests/wire_q05/route.rs"]
mod route;

fn tool(call: &ToolCall) -> Value {
    let parsed: Result<Value, _> = serde_json::from_str(&call.arguments);
    json!([
        call.id,
        call.name,
        parsed.unwrap_or(Value::Null),
        call.arguments_error.is_some(),
        call.arguments
    ])
}

fn assistant(msg: &AssistantMessage) -> Value {
    let calls: Vec<_> = msg
        .content
        .iter()
        .filter_map(|block| match block {
            AssistantContent::ToolCall { tool_call } => Some(tool(tool_call)),
            _ => None,
        })
        .collect();
    json!({"stop":msg.stop_reason.as_str(),"model":msg.model,"provider":msg.provider,"calls":calls,
        "text":opi_ai::message::assistant_content_text(&msg.content)})
}

fn message(msg: &Message) -> Value {
    match msg {
        Message::Assistant(msg) => json!(["assistant", assistant(msg)]),
        Message::ToolResult(msg) => json!([
            "result",
            msg.tool_call_id,
            msg.is_error,
            output_content_text(&msg.content)
        ]),
        Message::User(msg) => json!([
            "user",
            msg.content
                .iter()
                .filter_map(|part| match part {
                    InputContent::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<String>()
        ]),
        Message::System(msg) => json!([
            "system",
            msg.tools_added
                .iter()
                .map(|tool| &tool.name)
                .collect::<Vec<_>>()
        ]),
        _ => panic!("unexpected fixture message"),
    }
}

fn arguments(msg: &AssistantMessage, index: usize) -> &ToolCall {
    let AssistantContent::ToolCall { tool_call } = &msg.content[index] else {
        panic!("tool event index {index}");
    };
    tool_call
}

#[derive(Default)]
struct Observation {
    events: Vec<Value>,
    previews: Vec<Value>,
    steps: Vec<String>,
    proposals: Vec<Value>,
    values: Vec<Value>,
    faux_history: Vec<Value>,
    result: Option<Value>,
    parsers: HashMap<usize, ToolCallArgumentsStream>,
    finished: Vec<Value>,
    retained: Option<(usize, ToolCallDeltaPartial)>,
    received: usize,
    deltas: usize,
    serial_all: Vec<[u64; 2]>,
    serial_updates: Vec<[u64; 2]>,
    prompt_ns: u64,
}

impl Observation {
    fn event(&mut self, event: &AssistantStreamEvent, test: &Value) -> Option<usize> {
        use AssistantStreamEvent::*;
        let mut checkpoint = None;
        let row = match event {
            ToolCallStart {
                content_index,
                partial,
            } => {
                self.parsers
                    .insert(*content_index, ToolCallArgumentsStream::new());
                let call = arguments(partial, *content_index);
                json!(["tool_call_start", content_index, call.id, call.name])
            }
            ToolCallDelta {
                content_index,
                delta,
                partial,
            } => {
                self.deltas += 1;
                let redacted_empty = test["agent"] == true
                    && test["route"]["family"] == "mistral"
                    && self.deltas == 1;
                if !delta.is_empty() && delta != "late" && delta != "unindexed" && !redacted_empty {
                    let parser = self.parsers.get_mut(content_index).unwrap();
                    parser.append(delta);
                    self.received += 1;
                    let synchronized = test["checkpoints"]
                        .as_array()
                        .unwrap()
                        .contains(&json!(self.received));
                    let observe = synchronized
                        || test["observedOnly"]
                            .as_array()
                            .is_some_and(|points| points.contains(&json!(self.received)));
                    if observe {
                        let raw = &arguments(partial, *content_index).arguments;
                        let display =
                            match (test["agent"].as_bool(), test["route"]["family"].as_str()) {
                                (
                                    Some(false),
                                    Some("chat" | "responses" | "anthropic" | "bedrock"),
                                ) => parser.snapshot(),
                                _ => serde_json::from_str(raw).unwrap_or(Value::Null),
                            };
                        self.previews
                            .push(json!([self.received, content_index, display, raw]));
                        self.steps.push(format!("preview:{}", self.received));
                        self.retained
                            .get_or_insert_with(|| (*content_index, partial.clone()));
                        checkpoint = synchronized.then_some(self.received);
                    }
                }
                json!(["tool_call_delta", content_index, delta])
            }
            ToolCallEnd {
                content_index,
                tool_call,
                ..
            } => {
                self.steps.push(format!("block_end:{content_index}"));
                json!(["tool_call_end", content_index, tool(tool_call)])
            }
            Start { .. } => json!(["start", null]),
            TextStart { content_index, .. } => json!(["text_start", content_index]),
            TextDelta { content_index, .. } => json!(["text_delta", content_index]),
            TextEnd { content_index, .. } => json!(["text_end", content_index]),
            ThinkingStart { content_index, .. } => json!(["thinking_start", content_index]),
            ThinkingDelta { content_index, .. } => json!(["thinking_delta", content_index]),
            ThinkingEnd { content_index, .. } => json!(["thinking_end", content_index]),
            Done { reason, .. } => json!(["done", reason.as_str()]),
            other => panic!("unexpected stream event {other:?}"),
        };
        self.events.push(row);
        checkpoint
    }
}

type Trace = Arc<Mutex<Observation>>;

struct FixtureTool(ToolDef, Trace);

impl Tool for FixtureTool {
    fn definition(&self) -> ToolDef {
        self.0.clone()
    }

    fn execute(
        &self,
        _: &str,
        args: Value,
        _: CancellationToken,
        _: Option<opi_agent::tool::UpdateCallback>,
    ) -> Pin<Box<dyn Future<Output = Result<ToolResult, ToolError>> + Send>> {
        let mut trace = self.1.lock().unwrap();
        trace.steps.push("execute".into());
        trace.values.push(args);
        Box::pin(async {
            Ok(ToolResult {
                content: vec![OutputContent::Text {
                    text: "recorded".into(),
                }],
                details: None,
                is_error: false,
                terminate: false,
                truncated: false,
                diagnostics: vec![],
            })
        })
    }
}

struct Authorization(Trace);

impl ToolAuthorizer for Authorization {
    fn authorize(
        &self,
        request: ToolAuthorizationRequest,
        cancel: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<AuthorizationDecision, AuthorizationError>> + Send>>
    {
        let mut trace = self.0.lock().unwrap();
        trace.steps.push("validated".into());
        trace.proposals.push(request.arguments.clone());
        common::PermissiveAuthorizer.authorize(request, cancel)
    }
}

struct Hooks(Trace);

impl AgentHooks for Hooks {
    fn finish_turn<'a>(
        &'a self,
        turn: FinishTurnContext<'a>,
        _: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<TurnDecision, AgentError>> + Send + 'a>> {
        let AgentMessage::Llm(Message::Assistant(msg)) = turn.message else {
            panic!("expected assistant at finish_turn");
        };
        let mut trace = self.0.lock().unwrap();
        trace
            .steps
            .push(format!("finish:{}", msg.stop_reason.as_str()));
        trace.finished.push(assistant(msg));
        Box::pin(async { Ok(TurnDecision::Natural) })
    }
}

async fn acknowledge(origin: &str, id: &str, checkpoint: usize) {
    let address = origin.strip_prefix("http://127.0.0.1:").unwrap();
    let mut socket = TcpStream::connect(format!("127.0.0.1:{address}"))
        .await
        .unwrap();
    socket.write_all(format!("GET /ack/{id}/{checkpoint} HTTP/1.1\r\nHost: 127.0.0.1:{address}\r\nConnection: close\r\n\r\n").as_bytes())
        .await.unwrap();
    let mut status = String::new();
    BufReader::new(socket).read_line(&mut status).await.unwrap();
    assert!(status.contains(" 204 "), "{id}/{checkpoint}: {status}");
}

async fn deliver(
    trace: &Trace,
    event: &AssistantStreamEvent,
    test: &Value,
    origin: &str,
    cancel: &CancellationToken,
) {
    let (checkpoint, count) = {
        let mut trace = trace.lock().unwrap();
        let checkpoint = trace.event(event, test);
        (checkpoint, trace.received)
    };
    if let Some(number) = checkpoint.filter(|_| !test["route"].is_null()) {
        acknowledge(origin, test["id"].as_str().unwrap(), number).await;
    }
    if test["mode"] == "cancel"
        && count > 0
        && count
            == test["cancelAt"]
                .as_u64()
                .map(|value| value as usize)
                .unwrap_or_else(|| test["parts"].as_array().unwrap().len())
        && !cancel.is_cancelled()
    {
        trace.lock().unwrap().steps.push("cancel".into());
        cancel.cancel();
    }
}

async fn run(test: Arc<Value>, fixture: &Value, origin: &str) -> Value {
    let trace = Trace::default();
    let prompt = fixture["prompt"].as_str().unwrap();
    let max_tokens = fixture["maxTokens"].as_u64();
    let id = test["id"].as_str().unwrap();
    let event_cost = test["eventCost"] == true;
    let (models, record, faux) = if test["route"].is_null() {
        let faux = FauxProvider::new(FauxOptions {
            api: Some(ApiId::new("faux:json-fixture")),
            token_size: (Some(8), Some(8)),
            tokens_per_second: if test["mode"] == "cancel" {
                Some(120.0)
            } else if test["name"].as_str().unwrap().starts_with("long-") {
                Some(16000.0)
            } else {
                None
            },
            ..Default::default()
        });
        let mut reply = faux_assistant_message([faux_tool_call(
            "write",
            test["final"].as_object().unwrap().clone(),
            Some("call_1".into()),
        )]);
        reply.stop_reason = if test["mode"] == "length" {
            StopReason::Length
        } else {
            StopReason::ToolUse
        };
        let trace_for_factory = trace.clone();
        faux.set_responses([
            reply.into(),
            FauxResponse::factory(move |call| async move {
                let mut trace = trace_for_factory.lock().unwrap();
                trace
                    .faux_history
                    .extend(call.request.context.messages().iter().map(message));
                trace.steps.push("followup_request".into());
                Ok(faux_assistant_message([faux_text("received")]))
            }),
        ]);
        let mut models = Models::new();
        faux.register(&mut models).unwrap();
        (models, faux.default_model(), Some(faux))
    } else {
        let mut route: route::Route = serde_json::from_value(test["route"].clone()).unwrap();
        let prefix = test["route"]["rust_suffix"].as_str().unwrap_or(&route.base);
        route.base = format!("{origin}/{id}{prefix}");
        let (models, record) = if event_cost {
            let wire = route.api.parse().unwrap();
            let source = OpenAiResponsesSourceCompat {
                supports_grammar_tools: Some(true),
                ..Default::default()
            };
            let compat = match wire {
                opi_ai::WireApi::AzureOpenAiResponses => {
                    WireCompat::AzureOpenAiResponses(OpenAiResponsesCompat {
                        source,
                        ..Default::default()
                    })
                }
                opi_ai::WireApi::OpenAiCodexResponses => {
                    WireCompat::OpenAiCodexResponses(OpenAiCodexResponsesCompat {
                        source,
                        ..Default::default()
                    })
                }
                _ => panic!("unsupported grammar fixture route"),
            };
            let model = ModelInfo::new(
                &route.model,
                &route.model,
                wire,
                opi_ai::registry::ModelCapabilities::new(128_000, 4_096),
            )
            .with_compat(compat)
            .unwrap();
            route.register_model(model)
        } else {
            route.register()
        };
        (models, record, None)
    };
    let model = format!("{}:{}", record.provider_id(), record.model_id());
    let cancel = CancellationToken::new();
    let user = Message::User(UserMessage {
        content: vec![InputContent::Text {
            text: prompt.into(),
        }],
        timestamp_ms: 0,
    });
    let context = normalize_context(Context {
        messages: vec![user.clone()],
        ..Default::default()
    })
    .unwrap();
    let mut history = Vec::new();
    let mut run_history = Vec::new();
    let mut run_error = None;
    if test["agent"] == true {
        let mut tools: Vec<Box<dyn Tool>> = vec![Box::new(FixtureTool(
            ToolDef {
                name: "write".into(),
                description: "Record a synthetic value".into(),
                input_schema: fixture["schema"].clone(),
                constrained_sampling: None,
            },
            trace.clone(),
        ))];
        if event_cost {
            tools.push(Box::new(FixtureTool(ToolDef {
                name: "write_grammar".into(), description: "Fixture grammar input".into(),
                input_schema: json!({"type": "object", "properties": {"source": {"type": "string"}}, "required": ["source"]}),
                constrained_sampling: Some(ConstrainedSampling::Grammar {
                    openai_lark: Some("start: /(.|\\n)+/".into()), openai_regex: None,
                }),
            }, trace.clone())));
        }
        let registry = common::registrations_from(tools);
        let mut agent = Agent::new(
            Arc::new(models),
            registry,
            Some(Arc::new(Authorization(trace.clone()))),
            model,
            None,
            InferenceConfig {
                max_tokens,
                ..Default::default()
            },
            Default::default(),
            Box::new(Hooks(trace.clone())),
        )
        .unwrap();
        let mut options = AgentRequestOptions::default();
        options.cache_retention = CacheRetention::Disabled;
        if event_cost {
            options.transport = if test["route"]["transport"] == "websocket" {
                TransportPreference::Websocket
            } else {
                TransportPreference::Sse
            };
        }
        options.timeout = Some(Duration::from_secs(75));
        options.callbacks = RequestCallbacks::new().with_on_payload(Arc::new({
            let trace = trace.clone();
            move |_| {
                trace.lock().unwrap().steps.push("payload".into());
                Ok(None)
            }
        }));
        agent.set_request_options(options);
        agent.subscribe_async({
            let trace = trace.clone();
            let test = test.clone();
            let origin = origin.to_owned();
            move |event, cancel| {
                let (trace, test, origin) = (trace.clone(), test.clone(), origin.clone());
                async move {
                    if event_cost {
                        let start = Instant::now();
                        let encoded = serde_json::to_string(event.as_ref()).unwrap();
                        let sample = [encoded.len() as u64, start.elapsed().as_nanos() as u64];
                        let mut trace = trace.lock().unwrap();
                        trace.serial_all.push(sample);
                        if matches!(event.as_ref(), AgentEvent::MessageUpdate { assistant_event, .. }
                            if matches!(assistant_event.as_ref(), AssistantStreamEvent::ToolCallDelta { .. })) {
                            trace.serial_updates.push(sample);
                        }
                    }
                    if let AgentEvent::MessageUpdate {
                        assistant_event, ..
                    } = event.as_ref()
                    {
                        deliver(&trace, assistant_event, &test, &origin, &cancel).await;
                        return;
                    }
                    let mut trace = trace.lock().unwrap();
                    let step = match event.as_ref() {
                        AgentEvent::MessageEnd {
                            message: AgentMessage::Llm(Message::Assistant(msg)),
                        } => {
                            trace.result.get_or_insert_with(|| assistant(msg));
                            format!("assistant_end:{}", msg.stop_reason.as_str())
                        }
                        AgentEvent::MessageEnd {
                            message: AgentMessage::Llm(Message::ToolResult(_)),
                        } => "history_result".into(),
                        AgentEvent::ToolExecutionStart { .. } => "tool_start".into(),
                        AgentEvent::ToolExecutionEnd { is_error, .. } => {
                            format!("tool_end:{is_error}")
                        }
                        AgentEvent::TurnStart => "turn_start".into(),
                        AgentEvent::TurnEnd { .. } => "turn_end".into(),
                        AgentEvent::AgentEnd { .. } => "agent_end".into(),
                        _ => return,
                    };
                    trace.steps.push(step);
                }
            }
        });
        let started = event_cost.then(Instant::now);
        let run = tokio::time::timeout(
            Duration::from_secs(90),
            agent.prompt_messages(vec![AgentMessage::Llm(user)]),
        )
        .await
        .expect(id);
        if let Some(started) = started {
            trace.lock().unwrap().prompt_ns = started.elapsed().as_nanos() as u64;
        }
        run_error = Some(run.error().is_some());
        run_history.extend(run.messages().iter().filter_map(|entry| match entry {
            AgentMessage::Llm(msg) => Some(message(msg)),
            _ => None,
        }));
        history = agent
            .messages_snapshot()
            .iter()
            .filter_map(|entry| match entry {
                AgentMessage::Llm(msg) => Some(message(msg)),
                _ => None,
            })
            .collect();
    } else {
        let mut call = models.stream_simple(
            record,
            Request {
                model,
                context,
                cancel: cancel.clone(),
                timeout: Some(Duration::from_secs(75)),
                cache_retention: CacheRetention::Disabled,
                projection: Default::default(),
                max_tokens: None,
                temperature: None,
                sampling_params: None,
                thinking: Default::default(),
                stop_sequences: vec![],
                metadata: None,
                extra_headers: vec![],
                session_id: None,
                callbacks: Default::default(),
                telemetry_context: None,
                transport: TransportPreference::Sse,
            },
            SimpleOptions {
                max_tokens,
                ..Default::default()
            },
        );
        while let Some(event) = call.next().await {
            match event {
                Ok(event) => deliver(&trace, &event, &test, origin, &cancel).await,
                Err(error) => trace
                    .lock()
                    .unwrap()
                    .events
                    .push(json!(["error", error.message().stop_reason.as_str()])),
            }
        }
        let outcome = call.result().await;
        let msg = match &outcome {
            Ok(msg) => msg,
            Err(error) => error.message(),
        };
        trace.lock().unwrap().result = Some(assistant(msg));
    }
    let trace = trace.lock().unwrap();
    let retained = trace
        .retained
        .as_ref()
        .map(|(index, snapshot)| &arguments(snapshot, *index).arguments);
    let mut report = json!({"id":id,"events":trace.events,"previews":trace.previews,"result":trace.result,"steps":trace.steps,
        "values":trace.values,"proposals":trace.proposals,"history":history,"fauxHistory":trace.faux_history,
        "runHistory":run_history,"runError":run_error,"finished":trace.finished,
        "calls":faux.map(|faux|faux.state().call_count),"retained":retained});
    if event_cost {
        report["serial"] = json!({ "all": trace.serial_all, "updates": trace.serial_updates, "prompt_ns": trace.prompt_ns });
    }
    report
}

fn utility(path: &str) -> Value {
    let cases: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let mut observed = serde_json::Map::new();
    let mut checkpoints = 0;
    for (name, rows) in cases.as_object().unwrap() {
        let mut stream = ToolCallArgumentsStream::new();
        let rows: Vec<_> = rows.as_array().unwrap().iter().map(|row| {
            let delta = row["delta"].as_str().unwrap();
            stream.append(delta);
            let typed = stream.snapshot();
            let (final_text, error) = stream.finish();
            assert_eq!(finalize_tool_arguments(stream.text().into()), (final_text.clone(), error.clone()));
            checkpoints += 1;
            json!({"delta":delta,"typed":typed,"legacy":parse_streaming_json(stream.text()),
                "final": if error.is_some() { json!({}) } else { serde_json::from_str(&final_text).unwrap() },
                "invalid":error.is_some()})
        }).collect();
        observed.insert(name.clone(), json!(rows));
    }
    json!({"rows":observed,"checkpoints":checkpoints})
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let args: Vec<_> = std::env::args().collect();
    if args[1] == "--utility" {
        println!("{}", utility(&args[2]));
        return;
    }
    let fixture: Value = serde_json::from_slice(&std::fs::read(&args[1]).unwrap()).unwrap();
    let mut observations = Vec::new();
    for test in fixture["cases"].as_array().unwrap() {
        observations.push(run(Arc::new(test.clone()), &fixture, &args[2]).await);
    }
    println!("{}", serde_json::to_string(&observations).unwrap());
}
