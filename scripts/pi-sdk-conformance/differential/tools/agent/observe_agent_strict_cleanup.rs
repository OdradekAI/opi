//! External consumer linked to the normal release libraries.
use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use opi_agent::diagnostic_sink::RecordingSink;
use opi_agent::{
    Agent, AgentError, AgentEvent, AgentHooks, AgentLoopConfig, AgentMessage, AgentRequestOptions,
    Tool, ToolError, ToolResult,
};
use opi_ai::auth::{AuthContext, AuthContextError};
use opi_ai::callbacks::RequestCallbacks;
use opi_ai::codex_resources::CleanupError;
use opi_ai::constrained_sampling::{ConstrainedSampling, StrictPreference};
use opi_ai::http::{HttpClient, HttpClientBuilder, TlsOptions};
use opi_ai::message::{
    AssistantContent, AssistantMessage, InputContent, Message, ToolDef, UserMessage,
};
use opi_ai::provider::{CacheRetention, ProviderErrorCategory, Request};
use opi_ai::providers::collection::{BuiltinOverrides, register_builtin};
use opi_ai::retry::RetryConfig;
use opi_ai::stream::AssistantStreamEvent;
use opi_ai::transcript::{Context, normalize_context};
use opi_ai::{ChatModelRecord, Models, SimpleOptions};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

#[path = "../../../../../crates/opi-agent/tests/common/mod.rs"]
mod common;
mod observe_agent_compatibility;

const BEDROCK: &str = "amazon-bedrock";
const ANTHROPIC: &str = "anthropic";
const CANARY: &str = "private-strict-fixture-message";
const TIMEOUT: Duration = Duration::from_secs(8);

struct FixtureAuth(BTreeMap<String, String>);

impl AuthContext for FixtureAuth {
    fn env(&self, name: &str) -> Result<Option<String>, AuthContextError> {
        Ok(self.0.get(name).cloned())
    }

    fn file_exists(&self, _: &str) -> Result<bool, AuthContextError> {
        Ok(false)
    }
}

fn collections(
    env: &BTreeMap<String, String>,
    origin: &str,
    client: &Arc<HttpClient>,
    mode: &str,
) -> [Arc<Models>; 2] {
    let mut scoped = env.clone();
    scoped.insert("AWS_RETRY_MODE".into(), mode.into());
    scoped.insert("AWS_MAX_ATTEMPTS".into(), "2".into());
    let auth = Arc::new(FixtureAuth(scoped));
    std::array::from_fn(|_| {
        let mut models = Models::new();
        let mut overrides = BuiltinOverrides::default();
        overrides.aws_auth.base_url = Some(origin.into());
        overrides.base_urls.insert(ANTHROPIC.into(), origin.into());
        register_builtin(&mut models, auth.clone(), client.clone(), &overrides).unwrap();
        Arc::new(models)
    })
}

fn strict_tools(step: &Value) -> Vec<ToolDef> {
    let extra = (0..step["extraPrefer"].as_u64().unwrap())
        .map(|index| (format!("prefer_{index}"), Some(StrictPreference::Prefer)));
    let optional_fields = step["optionalFields"].as_u64().unwrap();
    [
        ("prefer", Some(StrictPreference::Prefer)),
        ("require", Some(StrictPreference::Require)),
        ("ordinary", None),
    ]
    .into_iter()
    .filter(|(name, _)| *name != "prefer" || step["requireOnly"] != true)
    .map(|(name, strict)| (name.to_owned(), strict))
    .chain(extra)
    .map(|(name, strict)| {
        let properties = if name == "prefer" && optional_fields != 0 {
            serde_json::Map::from_iter(
                (0..optional_fields)
                    .map(|index| (format!("query_{index}"), json!({"type":"string"}))),
            )
        } else {
            serde_json::Map::from_iter([("query".into(), json!({"type":"string"}))])
        };
        ToolDef {
            description: name.clone(),
            name,
            input_schema: json!({"type":"object","properties":properties}),
            constrained_sampling: strict.map(|strict| ConstrainedSampling::JsonSchema { strict }),
        }
    })
    .collect()
}

fn word(value: &Value) -> &str {
    value.as_str().unwrap()
}

#[derive(Default)]
struct Log {
    phases: Vec<String>,
    agent: Vec<String>,
    stream: Vec<&'static str>,
    payloads: Vec<Vec<Value>>,
    executes: usize,
    assistant_end: Option<String>,
}

type Trace = Arc<Mutex<Log>>;

fn phase(trace: &Trace, name: impl Into<String>) {
    trace.lock().unwrap().phases.push(name.into());
}

fn cancel(trace: &Trace, token: &CancellationToken) {
    phase(trace, "cancel");
    token.cancel();
}

fn stream_event(trace: &Trace, event: &'static str, abort_body: bool, token: &CancellationToken) {
    {
        let mut log = trace.lock().unwrap();
        log.stream.push(event);
        log.phases.push(format!("stream:{event}"));
    }
    if event == "text_delta" && abort_body {
        cancel(trace, token);
    }
}

fn event_name(event: &AssistantStreamEvent) -> &'static str {
    match event {
        AssistantStreamEvent::Start { .. } => "start",
        AssistantStreamEvent::TextStart { .. } => "text_start",
        AssistantStreamEvent::TextDelta { .. } => "text_delta",
        AssistantStreamEvent::TextEnd { .. } => "text_end",
        AssistantStreamEvent::Done { .. } => "done",
        _ => "other",
    }
}

fn role(message: &AgentMessage) -> &'static str {
    match message {
        AgentMessage::Llm(Message::User(_)) => "user",
        AgentMessage::Llm(Message::Assistant(_)) => "assistant",
        AgentMessage::Llm(Message::System(_)) => "system",
        _ => "other",
    }
}

struct ObserverDrop(Trace);

impl Drop for ObserverDrop {
    fn drop(&mut self) {
        phase(&self.0, "observer-dropped");
    }
}

fn callbacks(
    step: &Value,
    trace: Trace,
    token: CancellationToken,
    models: Arc<Models>,
) -> RequestCallbacks {
    let effect = step["effect"].as_str().map(str::to_owned);
    let session = step["session"].as_str().map(str::to_owned);
    RequestCallbacks::new()
        .with_async_on_payload({
            let (trace, token, effect) = (trace.clone(), token.clone(), effect.clone());
            move |body| {
                let (trace, token, effect) = (trace.clone(), token.clone(), effect.clone());
                async move {
                    let count = {
                        let mut log = trace.lock().unwrap();
                        log.phases.push("payload".into());
                        log.payloads.push(
                            body.get("tools")
                                .unwrap_or(&body["toolConfig"]["tools"])
                                .as_array()
                                .unwrap()
                                .iter()
                                .map(|item| item.get("toolSpec").unwrap_or(item).clone())
                                .collect(),
                        );
                        log.payloads.len()
                    };
                    if count == 2 && effect.as_deref() == Some("abort-variant") {
                        cancel(&trace, &token);
                    }
                    Ok(None)
                }
            }
        })
        .with_async_on_response(move |status, _| {
            let (trace, token, effect, models, session) = (
                trace.clone(),
                token.clone(),
                effect.clone(),
                models.clone(),
                session.clone(),
            );
            async move {
                phase(&trace, format!("response:{status}"));
                if status == 400 {
                    match effect.as_deref() {
                        Some("abort-rejection") => {
                            let _guard = ObserverDrop(trace.clone());
                            cancel(&trace, &token);
                            tokio::time::sleep(Duration::from_millis(80)).await;
                            phase(&trace, "observer-released");
                        }
                        Some("cleanup-rejection") => {
                            models
                                .cleanup_session_resources(session.as_deref())
                                .await
                                .unwrap();
                            phase(&trace, "cleanup");
                        }
                        Some("reject-response") => {
                            return Err(opi_ai::callbacks::CallbackError::new(
                                "fixture response hook",
                            ));
                        }
                        _ => {}
                    }
                }
                if status == 429 && effect.as_deref() == Some("abort-backoff") {
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(120)).await;
                        cancel(&trace, &token);
                    });
                }
                Ok(())
            }
        })
}

fn terminal(
    message: Option<&AssistantMessage>,
    stop: &str,
    exposed: &str,
    secrets: &[&str],
) -> Value {
    let text = message.map_or_else(String::new, assistant_text);
    let downgrade: Vec<_> = message
        .into_iter()
        .flat_map(|msg| &msg.diagnostics)
        .filter(|diag| diag.reason == "strict_tool_limits_exceeded")
        .map(|diag| &diag.kind)
        .collect();
    json!({"stop":stop,"text":text,"downgrade":downgrade,"canary":exposed.contains(CANARY),
        "leakedCredential":secrets.iter().any(|value| exposed.contains(value))})
}

fn assistant_text(message: &AssistantMessage) -> String {
    message
        .content
        .iter()
        .filter_map(|part| match part {
            AssistantContent::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

struct UncalledTool(ToolDef, Trace);

impl Tool for UncalledTool {
    fn definition(&self) -> ToolDef {
        self.0.clone()
    }

    fn execute(
        &self,
        _: &str,
        _: Value,
        _: CancellationToken,
        _: Option<opi_agent::tool::UpdateCallback>,
    ) -> Pin<Box<dyn Future<Output = Result<ToolResult, ToolError>> + Send>> {
        self.1.lock().unwrap().executes += 1;
        panic!("the fixture never proposes tool execution");
    }
}

struct Hooks;
impl AgentHooks for Hooks {}

async fn run_agent(
    models: Arc<Models>,
    step: &Value,
    fixture: &Value,
    spec: String,
    trace: Trace,
    secrets: &[&str],
) -> (Value, Vec<&'static str>, Vec<String>) {
    let registrations = common::registrations_from(
        strict_tools(step)
            .into_iter()
            .map(|definition| Box::new(UncalledTool(definition, trace.clone())) as Box<dyn Tool>)
            .collect(),
    );
    let retries = step["retries"].as_u64().unwrap() as u32;
    let config = AgentLoopConfig {
        retry: (retries != 0).then(|| RetryConfig {
            max_attempts: retries,
            ..Default::default()
        }),
    };
    let max_tokens = fixture["maxTokens"].as_u64();
    let mut agent = Agent::new(
        models.clone(),
        registrations,
        Some(common::permissive_authorizer()),
        spec,
        None,
        opi_agent::loop_types::InferenceConfig {
            max_tokens,
            ..Default::default()
        },
        config,
        Box::new(Hooks),
    )
    .unwrap();
    let token = agent.cancel_token();
    agent.set_session_id(step["session"].as_str().map(str::to_owned));
    let diagnostics = Arc::new(RecordingSink::new());
    agent.set_diagnostic_sink(Some(diagnostics.clone()));
    let mut options = AgentRequestOptions::default();
    options.cache_retention = CacheRetention::Disabled;
    options.timeout = Some(TIMEOUT);
    options.extra_headers = vec![(
        "x-fixture-step".into(),
        format!("rust/{}", word(&step["id"])),
    )];
    options.callbacks = callbacks(step, trace.clone(), token.clone(), models);
    agent.set_request_options(options);
    let abort_body = step["effect"] == "abort-body";
    let listener = trace.clone();
    agent.subscribe(Box::new(move |event| {
        let name = match event {
            AgentEvent::AgentStart => "agent_start".into(),
            AgentEvent::AgentEnd { .. } => "agent_end".into(),
            AgentEvent::TurnStart => "turn_start".into(),
            AgentEvent::TurnEnd { .. } => "turn_end".into(),
            AgentEvent::MessageStart { message } => format!("message_start:{}", role(message)),
            AgentEvent::MessageEnd { message } => {
                if let AgentMessage::Llm(Message::Assistant(msg)) = message {
                    listener.lock().unwrap().assistant_end = Some(assistant_text(msg));
                }
                format!("message_end:{}", role(message))
            }
            AgentEvent::MessageUpdate {
                assistant_event, ..
            } => {
                stream_event(&listener, event_name(assistant_event), abort_body, &token);
                "message_update:assistant".into()
            }
            AgentEvent::AutoRetryStart {
                attempt,
                max_attempts,
                ..
            } => format!("retry:{attempt}:{max_attempts}"),
            AgentEvent::AutoRetryEnd {
                success, attempt, ..
            } => format!("retry_end:{attempt}:{success}"),
            _ => "other".into(),
        };
        let mut log = listener.lock().unwrap();
        log.phases.push(format!("agent:{name}"));
        log.agent.push(name);
    }));
    let run = agent.prompt(word(&fixture["prompt"])).await;
    let message = run.messages().iter().rev().find_map(|entry| match entry {
        AgentMessage::Llm(Message::Assistant(msg)) => Some(msg),
        _ => None,
    });
    let stop = match run.error() {
        Some(AgentError::Cancelled) => "aborted",
        Some(_) => "error",
        None => message.unwrap().stop_reason.as_str(),
    };
    let exposed = format!("{:?} {:?}", run.error(), message);
    let history = agent.messages_snapshot().iter().map(role).collect();
    let diag = diagnostics
        .snapshot()
        .into_iter()
        .map(|diagnostic| diagnostic.code.to_owned())
        .collect();
    (terminal(message, stop, &exposed, secrets), history, diag)
}

fn sdk_request(
    models: &Arc<Models>,
    step: &Value,
    fixture: &Value,
    spec: String,
    trace: &Trace,
    token: &CancellationToken,
) -> Request {
    Request {
        model: spec,
        context: normalize_context(Context {
            messages: vec![Message::User(UserMessage {
                content: vec![InputContent::Text {
                    text: word(&fixture["prompt"]).into(),
                }],
                timestamp_ms: 0,
            })],
            tools: strict_tools(step),
            ..Default::default()
        })
        .unwrap(),
        max_tokens: fixture["maxTokens"].as_u64(),
        timeout: Some(TIMEOUT),
        cancel: token.clone(),
        callbacks: callbacks(step, trace.clone(), token.clone(), models.clone()),
        session_id: step["session"].as_str().map(str::to_owned),
        cache_retention: CacheRetention::Disabled,
        extra_headers: vec![(
            "x-fixture-step".into(),
            format!("rust/{}", word(&step["id"])),
        )],
        projection: Default::default(),
        transport: Default::default(),
        temperature: None,
        sampling_params: Default::default(),
        thinking: Default::default(),
        stop_sequences: Vec::new(),
        metadata: None,
        telemetry_context: None,
    }
}

async fn run_sdk(
    models: Arc<Models>,
    step: &Value,
    fixture: &Value,
    provider: &str,
    model: &str,
    trace: Trace,
    secrets: &[&str],
) -> Value {
    let token = CancellationToken::new();
    let request = sdk_request(
        &models,
        step,
        fixture,
        format!("{provider}:{model}"),
        &trace,
        &token,
    );
    let record = ChatModelRecord::new(provider, models.get_model(provider, model).unwrap());
    let mut call = models.stream_simple(record, request, SimpleOptions::default());
    while let Some(item) = call.next().await {
        stream_event(
            &trace,
            item.as_ref().map_or("error", event_name),
            step["effect"] == "abort-body",
            &token,
        );
    }
    match call.result_after_cleanup().await {
        Ok(msg) => terminal(
            Some(&msg),
            msg.stop_reason.as_str(),
            &format!("{msg:?}"),
            secrets,
        ),
        Err(err) => {
            let stop = if err.cause().category() == ProviderErrorCategory::Cancelled {
                "aborted"
            } else {
                "error"
            };
            let mut outcome = terminal(Some(err.message()), stop, &format!("{err:?}"), secrets);
            outcome["category"] = json!(format!("{:?}", err.cause().category()));
            outcome
        }
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let [fixture_path, origin, ca, env] = args.as_slice() else {
        panic!("expected cases.json, loopback origin, CA and synthetic environment");
    };
    let port: u16 = origin
        .strip_prefix("https://127.0.0.1:")
        .unwrap()
        .parse()
        .unwrap();
    assert_ne!(port, 0);
    let fixture: Value = serde_json::from_slice(&std::fs::read(fixture_path).unwrap()).unwrap();
    let env: BTreeMap<String, String> = serde_json::from_str(env).unwrap();
    let secrets = [
        "AWS_SECRET_ACCESS_KEY",
        "AWS_SESSION_TOKEN",
        "ANTHROPIC_API_KEY",
        "INJECTED_ANTHROPIC_API_KEY",
    ]
    .map(|name| env[name].as_str());
    let client = Arc::new(
        HttpClientBuilder::new()
            .tls(
                TlsOptions::new()
                    .with_extra_roots_pem(&std::fs::read(ca).unwrap())
                    .unwrap(),
            )
            .build()
            .unwrap(),
    );
    let standard = collections(&env, origin, &client, "standard");
    let adaptive = collections(&env, origin, &client, "adaptive");
    let mut result = serde_json::Map::new();
    for (name, steps) in fixture["cases"].as_object().unwrap() {
        standard[0].cleanup_session_resources(None).await.unwrap();
        let mut rows = Vec::new();
        for step in steps.as_array().unwrap() {
            let collections = if step["smithy"] == "adaptive" {
                &adaptive
            } else {
                &standard
            };
            let models = collections[step["collection"].as_u64().unwrap() as usize].clone();
            let Some(route) = step["route"].as_str() else {
                let outcome = match models
                    .cleanup_session_resources(step["session"].as_str())
                    .await
                {
                    Ok(report) => {
                        assert_eq!(report, Default::default());
                        "ok"
                    }
                    Err(CleanupError::EmptySessionId) => "EmptySessionId",
                    Err(error) => panic!("cleanup failed: {error}"),
                };
                rows.push(json!({"id":step["id"],"cleanup":outcome}));
                continue;
            };
            let provider = if route == "bedrock" {
                BEDROCK
            } else {
                ANTHROPIC
            };
            let model = step["model"]
                .as_str()
                .unwrap_or_else(|| word(&fixture["models"][route]));
            let trace = Trace::default();
            let mut compatibility = Value::Null;
            let (outcome, history, diagnostics) = if step.get("compat").is_some() {
                let replay = observe_agent_compatibility::observe(
                    &models, &env, origin, &client, step, &fixture, provider, model, &trace,
                    &secrets,
                )
                .await;
                compatibility = replay.3;
                (replay.0, replay.1, replay.2)
            } else if step["entry"] == "agent" {
                run_agent(
                    models,
                    step,
                    &fixture,
                    format!("{provider}:{model}"),
                    trace.clone(),
                    &secrets,
                )
                .await
            } else {
                (
                    run_sdk(
                        models,
                        step,
                        &fixture,
                        provider,
                        model,
                        trace.clone(),
                        &secrets,
                    )
                    .await,
                    Vec::new(),
                    Vec::new(),
                )
            };
            if step["effect"] == "abort-body" {
                // Check the peer while the release consumer and its client
                // are still alive. Exiting the process could close a leak.
                let acknowledgement = client
                    .client()
                    .get(format!("{origin}/released/rust/{}", word(&step["id"])))
                    .timeout(Duration::from_secs(3))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(acknowledgement.status().as_u16(), 204);
            }
            let log = trace.lock().unwrap();
            let mut row = json!({"id":step["id"],"terminal":outcome,"history":history,"agentDiagnostics":diagnostics,
                "phases":log.phases,"agent":log.agent,"stream":log.stream,"payloads":log.payloads,"executes":log.executes,
                "assistantEnd":log.assistant_end});
            if !compatibility.is_null() {
                row["compatibility"] = compatibility;
            }
            rows.push(row);
        }
        result.insert(name.clone(), json!(rows));
    }
    println!("{}", Value::Object(result));
}
