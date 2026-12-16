//! Standalone consumer of the public Agent and AI release libraries.

use std::sync::{Arc, Mutex};

use futures_util::StreamExt;
use opi_agent::authority::RegisteredTool;
use opi_agent::loop_types::ModelSelection;
use opi_agent::tool::UpdateCallback;
use opi_agent::{
    Agent, AgentEvent, AgentHooks, AgentMessage, Tool, ToolDef, ToolError, ToolResult,
};
use opi_ai::api::stream_proxy::{PiStreamProxy, PiStreamProxyOptions};
use opi_ai::api::{ChatApi, ChatApiHandle, SimpleOptions};
use opi_ai::auth::{AuthResolver, ResolvedAuth};
use opi_ai::codex_resources::CallResourceLease;
use opi_ai::credential::BoxAuthFuture;
use opi_ai::http::HttpClient;
use opi_ai::message::{InputContent, Message, OutputContent, UserMessage};
use opi_ai::models::ChatModelRecord;
use opi_ai::provider::{EventStream, ProviderError, Request};
use opi_ai::stream::AssistantStreamEvent;
use opi_ai::transcript::{Context, normalize_context};
use opi_ai::types::ApiId;
use opi_ai::{
    AuthProvenanceSource, AuthScheme, ModelCapabilities, ModelInfo, Models, Provider,
    StaticAuthResolver, WireApi,
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

#[path = "../../../../../crates/opi-agent/tests/common/mod.rs"]
mod common;

type Log<T> = Arc<Mutex<Vec<T>>>;

struct Hooks;
impl AgentHooks for Hooks {}

struct FixtureAuth {
    revision: &'static str,
    log: Log<&'static str>,
}

impl AuthResolver for FixtureAuth {
    fn resolve(&self) -> BoxAuthFuture<'_, Result<ResolvedAuth, ProviderError>> {
        Box::pin(async {
            self.log.lock().unwrap().push(self.revision);
            StaticAuthResolver::new(
                AuthScheme::Bearer,
                format!("fixture-{}", self.revision).into(),
            )
            .resolve()
            .await
        })
    }
}

struct ProxyApi {
    id: ApiId,
    proxy_url: String,
    model: Value,
    http: Arc<HttpClient>,
}

impl ProxyApi {
    fn stream(&self, model: Value, request: Request, auth: ResolvedAuth) -> EventStream {
        PiStreamProxy::new(
            &self.proxy_url,
            model,
            PiStreamProxyOptions {
                transport: Some("auto".into()),
                ..Default::default()
            },
            self.http.clone(),
        )
        .unwrap()
        .stream_prepared(request, auth)
    }
}

impl ChatApi<()> for ProxyApi {
    fn api_id(&self) -> &ApiId {
        &self.id
    }

    fn provider_id(&self) -> &str {
        self.model["provider"].as_str().unwrap()
    }

    fn complete_record(&self) -> ModelInfo {
        let id = self.model["id"].as_str().unwrap();
        ModelInfo::new(
            id,
            id,
            WireApi::PiMessages,
            ModelCapabilities::new(8192, 512).with_streaming(true),
        )
    }

    fn simple_options(&self) {}

    fn skips_shared_request_preparation(&self, _: &ModelInfo) -> bool {
        true
    }

    fn stream_prepared(&self, request: Request, (): (), auth: ResolvedAuth) -> EventStream {
        self.stream(self.model.clone(), request, auth)
    }

    fn stream_model_resource_prepared(
        &self,
        model: ModelInfo,
        request: Request,
        (): (),
        auth: ResolvedAuth,
        _: Option<CallResourceLease>,
    ) -> EventStream {
        let mut wire = self.model.clone();
        wire["id"] = json!(model.id);
        wire["name"] = json!(model.display_name);
        self.stream(wire, request, auth)
    }
}

struct FixtureTool {
    definition: ToolDef,
    executions: Log<Value>,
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
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<ToolResult, ToolError>> + Send>> {
        self.executions.lock().unwrap().push(json!({
            "id": id, "args": args, "name": self.definition.name, "description": self.definition.description,
        }));
        let text = self.definition.description.clone();
        Box::pin(async move {
            Ok(ToolResult {
                content: vec![OutputContent::Text { text }],
                details: Some(json!({})),
                is_error: false,
                terminate: false,
                truncated: false,
                diagnostics: Vec::new(),
            })
        })
    }
}

struct Probe {
    input: Value,
    http: Arc<HttpClient>,
    auth: Log<&'static str>,
    executions: Log<Value>,
}

impl Probe {
    fn endpoint(&self) -> &str {
        self.input["endpoint"].as_str().unwrap()
    }

    fn provider(&self) -> &str {
        self.input["model"]["provider"].as_str().unwrap()
    }

    fn register(
        &self,
        models: &mut Models,
        id: &str,
        revision: &'static str,
    ) -> (ChatModelRecord, ChatApiHandle<()>) {
        let route = self.input["fixture"]["routes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|route| route["id"] == id)
            .unwrap();
        let mut model = self.input["model"].clone();
        model["api"] = route["api"].clone();
        model["id"] = route["model"].clone();
        model["name"] = route["model"].clone();
        let adapter = ProxyApi {
            id: ApiId::new(route["api"].as_str().unwrap()),
            proxy_url: format!("{}/{id}/{revision}", self.endpoint()),
            model,
            http: self.http.clone(),
        };
        let id = adapter.complete_record().id;
        let handle = models
            .register_chat_api_route(
                Arc::new(adapter),
                Arc::new(FixtureAuth {
                    revision,
                    log: self.auth.clone(),
                }),
                AuthProvenanceSource::Static,
            )
            .unwrap();
        let info = models.get_model(self.provider(), &id).unwrap();
        (ChatModelRecord::new(self.provider(), info), handle)
    }

    fn inventory(&self, models: &Models) -> Vec<String> {
        let mut ids: Vec<_> = models
            .get_models(Some(self.provider()))
            .into_iter()
            .map(|info| {
                assert_eq!(
                    models.get_model(self.provider(), &info.id),
                    Some(info.clone())
                );
                info.id
            })
            .collect();
        ids.sort();
        ids
    }

    fn tools(&self, defs: &Value) -> Vec<RegisteredTool> {
        common::registrations_from(
            defs.as_array()
                .unwrap()
                .iter()
                .map(|value| -> Box<dyn Tool> {
                    let mut schema =
                        json!({"type": "object", "properties": {"n": {"type": "number"}}});
                    if value["typed"] == true {
                        schema["properties"]["n"]["type"] = json!("integer");
                        schema["required"] = json!(["n"]);
                    }
                    Box::new(FixtureTool {
                        definition: ToolDef {
                            name: value["name"].as_str().unwrap().to_owned(),
                            description: value["description"].as_str().unwrap().to_owned(),
                            input_schema: schema,
                            constrained_sampling: None,
                        },
                        executions: self.executions.clone(),
                    })
                })
                .collect(),
        )
    }

    async fn sdk(
        &self,
        models: &mut Models,
        record: ChatModelRecord,
        native: Option<&ChatApiHandle<()>>,
        prompt: &str,
        replace_upper: bool,
    ) -> Value {
        let auth_start = self.auth.lock().unwrap().len();
        let request = Request {
            model: format!("{}:{}", record.provider_id(), record.model_id()),
            context: normalize_context(Context {
                messages: vec![Message::User(UserMessage {
                    content: vec![InputContent::Text {
                        text: prompt.to_owned(),
                    }],
                    timestamp_ms: opi_ai::time::now_ms(),
                })],
                ..Default::default()
            })
            .unwrap(),
            max_tokens: None,
            temperature: None,
            sampling_params: None,
            thinking: Default::default(),
            stop_sequences: Vec::new(),
            metadata: None,
            cancel: CancellationToken::new(),
            timeout: None,
            extra_headers: Vec::new(),
            cache_retention: Default::default(),
            session_id: None,
            callbacks: Default::default(),
            telemetry_context: None,
            projection: Default::default(),
            transport: Default::default(),
        };
        let mut stream = match native {
            Some(handle) => models.stream(record, request, handle.options(())).start(),
            None => models
                .stream_simple(record, request, SimpleOptions::default())
                .start(),
        };
        let mut events = Vec::new();
        while let Some(event) = stream.next().await {
            match event {
                Ok(event) => {
                    events.push(serde_json::to_value(&event).unwrap());
                    if replace_upper && matches!(event, AssistantStreamEvent::Start { .. }) {
                        self.register(models, "upper", "v2");
                    }
                    if let Some(frame) = frame(&event) {
                        ack(&self.http, self.endpoint(), frame).await;
                    }
                }
                Err(failure) => events.push(json!({
                    "type": "error", "error": failure.message(), "cause": failure.cause().to_string(),
                })),
            }
        }
        let result = stream
            .result()
            .await
            .unwrap_or_else(|error| error.into_parts().0);
        let entry = if native.is_some() { "native" } else { "simple" };
        json!({"entry": entry, "prompt": prompt, "events": events, "result": result,
            "auth": &self.auth.lock().unwrap()[auth_start..]})
    }

    async fn agent(
        &self,
        models: Models,
        selected: &ChatModelRecord,
        steps: &Value,
        initial: &Value,
    ) -> (Vec<Value>, Value) {
        let initial = self.tools(initial);
        let agent = Agent::new(
            Arc::new(models),
            initial,
            Some(common::permissive_authorizer()),
            format!("{}:{}", selected.provider_id(), selected.model_id()),
            None,
            Default::default(),
            Default::default(),
            Box::new(Hooks),
        );
        let mut agent = match agent {
            Ok(agent) => agent,
            Err(error) => return (Vec::new(), json!({"setupError": error.to_string()})),
        };
        let events: Log<AgentEvent> = Arc::default();
        let dynamic = self.input["scenario"]["kind"] == "dynamic";
        let steering = self.input["scenario"]["kind"] == "steering";
        let checkpoint = Arc::new(Mutex::new((false, false)));
        agent.subscribe_async({
            let http = self.http.clone();
            let endpoint = self.endpoint().to_owned();
            let events = events.clone();
            let control = agent.control_handle();
            let checkpoint = checkpoint.clone();
            move |event, _| {
                events.lock().unwrap().push(event.as_ref().clone());
                let phase = match event.as_ref() {
                    AgentEvent::MessageStart { message: AgentMessage::Llm(Message::Assistant(_)) } => Some("start"),
                    AgentEvent::MessageUpdate { assistant_event, .. } => frame(assistant_event),
                    _ => None,
                };
                let declaration = match event.as_ref() {
                    AgentEvent::MessageStart { message: AgentMessage::Llm(Message::System(_)) } => Some("message_start"),
                    AgentEvent::MessageEnd { message: AgentMessage::Llm(Message::System(_)) } => Some("message_end"),
                    _ => None,
                };
                let mut flags = checkpoint.lock().unwrap();
                if dynamic && phase == Some("toolcall_start") {
                    // The host stages the replacement while the old stream is still active.
                    // Applying it requires the idle Agent's mutable owner below.
                    flags.0 = true;
                }
                if steering
                    && !flags.1
                    && matches!(event.as_ref(),
                        AgentEvent::MessageEnd { message: AgentMessage::Llm(Message::System(system)) }
                        if !system.tools_added.is_empty())
                {
                    flags.1 = true;
                    control.steer("queued by declaration".into());
                }
                let endpoint = endpoint.clone();
                let http = http.clone();
                async move {
                    if let Some(phase) = declaration {
                        let response = http.client().get(format!("{endpoint}/checkpoint/{phase}")).send().await.unwrap();
                        assert_eq!(response.status(), 204);
                    }
                    if let Some(phase) = phase {
                        ack(&http, &endpoint, phase).await;
                    }
                }
            }
        });
        let mut runs = Vec::new();
        for (index, step) in steps.as_array().unwrap().iter().enumerate() {
            if let Some(model) = step["model"].as_str() {
                let mut state = agent.state_snapshot();
                let persisted = serde_json::to_vec(&state.context).unwrap();
                state.context = serde_json::from_slice(&persisted).unwrap();
                state.model_selection = ModelSelection::new(self.provider(), model);
                if let Err(error) = agent.replace_state(state) {
                    runs.push(json!({"setupError": error.to_string()}));
                    break;
                }
            }
            if let Some(defs) = step.get("tools") {
                agent
                    .set_tools(self.tools(defs), common::permissive_authorizer())
                    .unwrap();
            }
            let outcome = agent.prompt(step["prompt"].as_str().unwrap()).await;
            runs.push(json!({
                "events": std::mem::take(&mut *events.lock().unwrap()),
                "history": agent.messages_snapshot(),
                "failed": outcome.error().is_some(),
            }));
            if index == 0 && dynamic && checkpoint.lock().unwrap().0 {
                agent
                    .set_tools(
                        self.tools(&self.input["fixture"]["nextTools"]),
                        common::permissive_authorizer(),
                    )
                    .unwrap();
            }
        }
        let (staged, steered) = *checkpoint.lock().unwrap();
        (runs, json!({"staged": staged, "steered": steered}))
    }
}

async fn ack(client: &HttpClient, endpoint: &str, frame: &str) {
    let res = client
        .client()
        .get(format!("{endpoint}/observed/{frame}"))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 204);
}

fn frame(event: &AssistantStreamEvent) -> Option<&'static str> {
    Some(match event {
        AssistantStreamEvent::Start { .. } => "start",
        AssistantStreamEvent::TextStart { .. } => "text_start",
        AssistantStreamEvent::TextDelta { .. } => "text_delta",
        AssistantStreamEvent::TextEnd { .. } => "text_end",
        AssistantStreamEvent::ToolCallStart { .. } => "toolcall_start",
        AssistantStreamEvent::ToolCallDelta { .. } => "toolcall_delta",
        AssistantStreamEvent::ToolCallEnd { .. } => "toolcall_end",
        _ => return None,
    })
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let probe = Probe {
        input: serde_json::from_str(&std::env::var("OPI_PAIRED_AGENT_INPUT").unwrap()).unwrap(),
        http: Arc::new(HttpClient::new()),
        auth: Arc::default(),
        executions: Arc::default(),
    };
    let scenario = &probe.input["scenario"];
    let mut models = Models::new();
    let mut saved = std::collections::HashMap::new();
    for id in scenario["install"].as_array().unwrap() {
        let id = id.as_str().unwrap();
        saved.insert(id, probe.register(&mut models, id, "v1"));
    }
    let before = probe.inventory(&models);
    let mut calls = Vec::new();
    let mut agent_runs = Vec::new();
    let mut checkpoints = json!({});
    let after;
    match scenario["kind"].as_str().unwrap() {
        "routes" => {
            for id in ["upper", "lower"] {
                let (record, handle) = &saved[id];
                calls.push(
                    probe
                        .sdk(
                            &mut models,
                            record.clone(),
                            None,
                            &format!("simple {id}"),
                            false,
                        )
                        .await,
                );
                calls.push(
                    probe
                        .sdk(
                            &mut models,
                            record.clone(),
                            Some(handle),
                            &format!("native {id}"),
                            false,
                        )
                        .await,
                );
                let mut detached = record.info().clone();
                detached.id = format!("detached-{id}");
                detached.display_name = format!("Detached {id}");
                calls.push(
                    probe
                        .sdk(
                            &mut models,
                            ChatModelRecord::new(probe.provider(), detached),
                            None,
                            &format!("detached {id}"),
                            false,
                        )
                        .await,
                );
            }
            after = probe.inventory(&models);
            (agent_runs, checkpoints) = probe
                .agent(
                    models,
                    &saved["upper"].0,
                    &json!([
                        {"prompt": "agent upper"},
                        {"model": "route-lower", "prompt": "agent lower"},
                        {"model": "route-upper", "prompt": "agent return"},
                    ]),
                    &json!([]),
                )
                .await;
        }
        "upsert" => {
            calls.push(
                probe
                    .sdk(
                        &mut models,
                        saved["upper"].0.clone(),
                        None,
                        "captured upper",
                        true,
                    )
                    .await,
            );
            let renewed = models.get_model(probe.provider(), saved["upper"].0.model_id());
            if let Some(renewed) = renewed {
                calls.push(
                    probe
                        .sdk(
                            &mut models,
                            ChatModelRecord::new(probe.provider(), renewed),
                            None,
                            "new upper",
                            false,
                        )
                        .await,
                );
            }
            calls.push(
                probe
                    .sdk(
                        &mut models,
                        saved["lower"].0.clone(),
                        None,
                        "sibling lower",
                        false,
                    )
                    .await,
            );
            after = probe.inventory(&models);
        }
        "missing" => {
            for (index, api) in probe.input["fixture"]["missing"]
                .as_array()
                .unwrap()
                .iter()
                .enumerate()
            {
                let info = saved["upper"]
                    .0
                    .info()
                    .clone()
                    .with_api_id(ApiId::new(api.as_str().unwrap()));
                calls.push(
                    probe
                        .sdk(
                            &mut models,
                            ChatModelRecord::new(probe.provider(), info),
                            None,
                            &format!("unknown {index}"),
                            false,
                        )
                        .await,
                );
            }
            after = probe.inventory(&models);
        }
        kind => {
            after = probe.inventory(&models);
            let old = &probe.input["fixture"]["oldTools"];
            let empty = json!([]);
            let (initial, steps) = match kind {
                "dynamic" => {
                    let mut next = probe.input["fixture"]["nextTools"].clone();
                    next.as_array_mut().unwrap().reverse();
                    (
                        old,
                        json!([
                            {"prompt": "execute old lookup"},
                            {"prompt": "execute revised lookup"},
                            {"prompt": "only reorder", "tools": next},
                            {"prompt": "remove all", "tools": []},
                        ]),
                    )
                }
                "steering" => (
                    &empty,
                    json!([{"prompt": "trigger declaration", "tools": [old[0]]}]),
                ),
                _ => panic!("unknown scenario"),
            };
            (agent_runs, checkpoints) = probe
                .agent(models, &saved["upper"].0, &steps, initial)
                .await;
        }
    }
    println!(
        "{}",
        json!({
            "before": before, "after": after, "auth": *probe.auth.lock().unwrap(),
            "calls": calls, "agentRuns": agent_runs, "executions": *probe.executions.lock().unwrap(),
            "checkpoints": checkpoints,
        })
    );
}
