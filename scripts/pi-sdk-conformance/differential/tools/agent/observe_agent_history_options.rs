//! Standalone Agent and AI SDK consumer for the shared transcript and option corpus.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use opi_agent::loop_types::{InferenceConfig, ModelSelection, NextTurnState};
use opi_agent::tool::UpdateCallback;
use opi_agent::{
    Agent, AgentError, AgentEvent, AgentHooks, AgentLoopConfig, AgentMessage, AgentRequestOptions,
    Tool, ToolDef, ToolError, ToolResult,
};
use opi_ai::http::HttpClient;
use opi_ai::message::{Message, OutputContent};
use opi_ai::provider::Request;
use opi_ai::retry::RetryConfig;
use opi_ai::transcript::{Context, get_current_tools, normalize_context};
use opi_ai::{Models, SimpleOptions, ThinkingLevel};
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

#[path = "../../../../../crates/opi-agent/tests/common/mod.rs"]
mod common;
#[path = "../../../../../crates/opi-ai/tests/external_sdk/chat_requests.rs"]
mod fixtures;
#[path = "../../../../../crates/opi-ai/tests/external_sdk/paired_request_utilities.rs"]
mod options;
#[path = "../../../../../crates/opi-ai/tests/external_sdk/paired_transcript.rs"]
mod transcript;

type Timeline = Arc<Mutex<Vec<String>>>;

struct Hooks(Timeline);

impl AgentHooks for Hooks {
    fn transform_context(
        &self,
        messages: Vec<AgentMessage>,
        _: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<AgentMessage>, AgentError>> + Send>> {
        self.0.lock().unwrap().push("transform_context".into());
        Box::pin(async move { Ok(messages) })
    }

    fn convert_to_llm(&self, messages: &[AgentMessage]) -> Result<Vec<Message>, AgentError> {
        self.0.lock().unwrap().push("convert_to_llm".into());
        Ok(messages
            .iter()
            .map(|message| match message {
                AgentMessage::Llm(message) => message.clone(),
                _ => panic!("unexpected host message"),
            })
            .collect())
    }
}

#[derive(Default)]
struct Gates {
    a_started: Notify,
    release_a: Notify,
    a_ready: Notify,
}

struct FixtureTool {
    definition: ToolDef,
    timeline: Timeline,
    gates: Option<Arc<Gates>>,
}

impl Tool for FixtureTool {
    fn definition(&self) -> ToolDef {
        self.definition.clone()
    }

    fn execute(
        &self,
        id: &str,
        args: Value,
        _: CancellationToken,
        _: Option<UpdateCallback>,
    ) -> Pin<Box<dyn Future<Output = Result<ToolResult, ToolError>> + Send>> {
        let gates = self
            .gates
            .clone()
            .expect("a seeded history tool may not execute");
        let timeline = self.timeline.clone();
        let id = id.to_owned();
        Box::pin(async move {
            timeline.lock().unwrap().push(format!("exec:{id}"));
            if id == "call_a" {
                assert_eq!(args, json!({"n": 1}));
                gates.a_started.notify_one();
                gates.release_a.notified().await;
                timeline.lock().unwrap().push("ready:call_a".into());
                gates.a_ready.notify_one();
            } else {
                assert_eq!(id, "call_b");
                assert_eq!(args, json!({"n": 2}));
                gates.a_started.notified().await;
                timeline.lock().unwrap().push("ready:call_b".into());
            }
            Ok(ToolResult {
                content: vec![OutputContent::Text {
                    text: format!("result-{}", args["n"]),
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

fn install_request_options(
    agent: &mut Agent,
    request: &Request,
    simple: &SimpleOptions,
    max_retry_delay_ms: Option<u64>,
) {
    let mut options = AgentRequestOptions::default();
    options.projection = request.projection;
    options.transport = request.transport;
    options.sampling_params = request.sampling_params.clone();
    options.metadata = request.metadata.clone();
    options.timeout = simple.timeout.or(request.timeout);
    options.extra_headers = request.extra_headers.clone();
    options.cache_retention = request.cache_retention;
    options.callbacks = request.callbacks.clone();
    options.max_retry_delay_ms = max_retry_delay_ms;
    agent.set_request_options(options);
}

fn render_error(error: &AgentError) -> Value {
    let category = match error {
        AgentError::Provider(e) => Some(format!("{:?}", e.category())),
        AgentError::Cancelled => Some("Cancelled".into()),
        AgentError::InvalidNextTurnCandidate(_) => Some("InvalidNextTurnCandidate".into()),
        _ => None,
    };
    json!({"message":error.to_string(), "category":category})
}

async fn run_agent(
    models: Models,
    request: Request,
    simple: SimpleOptions,
    timeline: &Timeline,
    case: &Value,
    gates: Option<Arc<Gates>>,
) -> Value {
    let mut inference = InferenceConfig {
        max_tokens: request.max_tokens,
        temperature: request.temperature,
        thinking: request.thinking.clone(),
    };
    if inference.thinking.level == ThinkingLevel::None {
        inference.thinking.enabled = false;
    }
    let tools = get_current_tools(request.context.messages());
    let registrations = common::registrations_from(
        tools
            .into_iter()
            .map(|definition| {
                Box::new(FixtureTool {
                    definition,
                    timeline: timeline.clone(),
                    gates: gates.clone(),
                }) as Box<dyn Tool>
            })
            .collect(),
    );
    let messages: Vec<_> = request
        .context
        .messages()
        .iter()
        .cloned()
        .map(AgentMessage::Llm)
        .collect();
    let config = AgentLoopConfig {
        retry: case["maxRetries"].as_u64().map(|max| RetryConfig {
            max_attempts: max.try_into().unwrap(),
            ..RetryConfig::default()
        }),
    };
    let mut agent = match Agent::new(
        Arc::new(models),
        registrations,
        Some(common::permissive_authorizer()),
        request.model.clone(),
        None,
        inference.clone(),
        config,
        Box::new(Hooks(timeline.clone())),
    ) {
        Ok(agent) => agent,
        Err(error) => {
            return json!({"before":messages, "construction":render_error(&error), "events":[]});
        }
    };
    inference.max_tokens = simple.max_tokens.or(inference.max_tokens);
    inference.temperature = simple.temperature.or(inference.temperature);
    agent
        .replace_state(NextTurnState::new(
            messages,
            ModelSelection::parse_spec(&request.model).unwrap(),
            inference,
        ))
        .unwrap();
    install_request_options(
        &mut agent,
        &request,
        &simple,
        case["maxRetryDelayMs"].as_u64(),
    );
    let events = Arc::new(Mutex::new(Vec::new()));
    let abort = request.cancel.is_cancelled();
    agent.subscribe_async({
        let timeline = timeline.clone();
        let events = events.clone();
        move |event, cancel| {
            let timeline = timeline.clone();
            let events = events.clone();
            let gates = gates.clone();
            async move {
                let row = serde_json::to_value(event.as_ref()).unwrap();
                let name = row["type"].as_str().unwrap();
                let abort_now = name == "AgentStart" && abort;
                let suffix = if name == "MessageUpdate" {
                    format!(":{}", row["assistant_event"]["type"].as_str().unwrap())
                } else {
                    String::new()
                };
                timeline
                    .lock()
                    .unwrap()
                    .push(format!("event:{name}{suffix}"));
                events.lock().unwrap().push(row);
                if abort_now {
                    cancel.cancel();
                }
                if let Some(gates) = gates
                    && let AgentEvent::ToolExecutionEnd { tool_call_id, .. } = event.as_ref()
                    && tool_call_id == "call_b"
                {
                    assert!(
                        !timeline
                            .lock()
                            .unwrap()
                            .iter()
                            .any(|phase| phase == "ready:call_a")
                    );
                    gates.release_a.notify_one();
                    gates.a_ready.notified().await;
                }
            }
        }
    });
    let before = agent.messages_snapshot();
    let result = tokio::time::timeout(Duration::from_secs(12), agent.continue_from_context())
        .await
        .expect("agent and listeners settled");
    let history = agent.messages_snapshot();
    json!({"before":before, "history":history, "runMessages":result.messages(),
        "events":*events.lock().unwrap(), "error":result.error().map(render_error)})
}

async fn observe_transcripts(fixture: &Value, peer: &str, client: &Arc<HttpClient>) -> Value {
    let mut rows = Vec::new();
    for case in fixture["cases"].as_array().unwrap() {
        let transcript::TranscriptCase {
            models,
            request,
            stages,
            ..
        } = transcript::transcript_case(case, fixture, client, peer);
        let mut observed = run_agent(
            models,
            request,
            SimpleOptions::default(),
            &stages,
            case,
            None,
        )
        .await;
        observed["id"] = case["id"].clone();
        observed["timeline"] = json!(*stages.lock().unwrap());
        rows.push(observed);
    }
    json!({"rows":rows})
}

async fn observe_options(fixture: &Value, peer: &str, client: &Arc<HttpClient>) -> Value {
    let mut rows = Vec::new();
    for case in fixture["requests"].as_array().unwrap() {
        if case["nativeBudgets"].is_object() {
            continue;
        }
        let options::RequestCase {
            models,
            mut request,
            simple,
            trace,
            registration_error,
            ..
        } = options::request_case(case, fixture, client, peer, true);
        let gates = if case["parallel"] == true {
            request.context = normalize_context(Context {
                messages: request.context.messages().to_vec(),
                tools: serde_json::from_value(case["tools"].clone()).unwrap(),
                system_prompt: None,
            })
            .unwrap();
            Some(Arc::new(Gates::default()))
        } else {
            None
        };
        let mut observed = if let Some(error) = registration_error {
            json!({"construction":{"message":error,"category":"Registration"}, "events":[]})
        } else {
            run_agent(models, request, simple, &trace.stages, case, gates).await
        };
        observed["id"] = case["id"].clone();
        observed["timeline"] = json!(*trace.stages.lock().unwrap());
        observed["http"] = json!(*trace.http.lock().unwrap());
        observed["payload"] = json!(*trace.payload.lock().unwrap());
        rows.push(observed);
    }
    json!({"rows":rows})
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let [suite, path, peer, lane] = args.as_slice() else {
        panic!("suite fixture peer lane")
    };
    let origin = url::Url::parse(peer).unwrap();
    assert_eq!(origin.origin().ascii_serialization(), *peer);
    assert_eq!(origin.host_str(), Some("127.0.0.1"));
    assert_eq!(origin.scheme(), "http");
    let fixture: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let http = Arc::new(HttpClient::new());
    let result = match (suite.as_str(), lane.as_str()) {
        ("transcript", "ai") => transcript::snapshot(&fixture, peer).await,
        ("options", "ai") => options::snapshot(&fixture, peer).await,
        ("transcript", "agent") => observe_transcripts(&fixture, peer, &http).await,
        ("options", "agent") => observe_options(&fixture, peer, &http).await,
        _ => panic!("unknown suite or lane"),
    };
    println!("{result}");
}
