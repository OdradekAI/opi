//! Standalone consumer linked against Cargo's optimized public SDK libraries.

#[allow(dead_code)]
#[path = "../../../../../crates/opi-ai/tests/wire_q05/route.rs"]
mod fixture_route;

use std::future::Future;
use std::io::{self, BufRead, Write};
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use futures_util::StreamExt;
use opi_agent::authority::{
    AuthorizationDecision, AuthorizationError, CapabilityIdentity, RegisteredTool, RegistrationId,
    ToolAuthorizationRequest, ToolAuthorizer, ToolOrigin,
};
use opi_agent::evidence::{PermissionReference, PermissionScope, PolicyReference};
use opi_agent::hooks::{
    AfterToolCallContext, AfterToolCallResult, AgentHooks, BeforeToolCallContext,
    BeforeToolCallResult,
};
use opi_agent::loop_types::InferenceConfig;
use opi_agent::tool::{ExecutionMode, UpdateCallback, result};
use opi_agent::{Agent, Tool, ToolDef, ToolError, ToolResult};
use opi_ai::api::bedrock::{BedrockOptions, BedrockToolChoice};
use opi_ai::auth::{AuthScheme, ResolvedAuth};
use opi_ai::http::HttpClient;
use opi_ai::message::{ImageSource, InputContent, MediaType, Message, OutputContent, UserMessage};
use opi_ai::model_info::{
    AnthropicMessagesCompat, BedrockConverseStreamCompat, MistralConversationsCompat, ModelInfo,
    OpenAiCodexResponsesCompat, OpenAiCompletionsCompat, OpenAiResponsesCompat,
    OpenAiResponsesSourceCompat, WireCompat,
};
use opi_ai::provider::Request;
use opi_ai::providers::bedrock::BedrockProvider;
use opi_ai::transcript::{Context, normalize_context};
use opi_ai::{AwsSigV4Credentials, ModelCapabilities, WireApi};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

type Trace = Arc<Mutex<Vec<Value>>>;
type ToolFuture = Pin<Box<dyn Future<Output = Result<ToolResult, ToolError>> + Send>>;
type AuthorizationFuture =
    Pin<Box<dyn Future<Output = Result<AuthorizationDecision, AuthorizationError>> + Send>>;

#[derive(Deserialize)]
struct Case {
    id: String,
    route: fixture_route::Route,
    definition: ToolDef,
    #[serde(default)]
    also: Vec<ToolDef>,
    compat_strict: Option<bool>,
    policy: String,
    action: String,
    install: String,
    direct: Option<String>,
}

const PIXEL: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aLK0AAAAASUVORK5CYII=";

fn text(value: &str) -> Vec<OutputContent> {
    vec![OutputContent::Text { text: value.into() }]
}

struct Lookup {
    definition: ToolDef,
    action: String,
    trace: Trace,
}

impl Tool for Lookup {
    fn definition(&self) -> ToolDef {
        self.definition.clone()
    }

    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Sequential
    }

    fn execute(
        &self,
        call_id: &str,
        arguments: Value,
        _cancel: CancellationToken,
        update: Option<UpdateCallback>,
    ) -> ToolFuture {
        self.trace.lock().unwrap().push(json!([
            "execute",
            call_id,
            arguments,
            self.definition.description
        ]));
        let action = self.action.clone();
        Box::pin(async move {
            if let Some(update) = update {
                update(json!({"content": text("in progress")}));
            }
            match action.as_str() {
                "throw" => Err(ToolError::ExecutionFailed(
                    "fixture execution failed".into(),
                )),
                "error-result" => Ok(result::err(text("fixture tool error"))),
                "multiline" => Ok(result::ok(
                    ["part one", "part two"]
                        .into_iter()
                        .flat_map(text)
                        .collect(),
                    Value::Null,
                )),
                "blank" => Ok(result::ok(text("\u{feff} \t"), Value::Null)),
                "image" => Ok(result::ok(
                    vec![
                        OutputContent::Text {
                            text: "fixture image".into(),
                        },
                        OutputContent::Image {
                            source: ImageSource::Base64 { data: PIXEL.into() },
                            media_type: MediaType::Png,
                        },
                    ],
                    Value::Null,
                )),
                "success" => Ok(result::ok(
                    text("fixture tool result"),
                    json!({"fixture":"structured"}),
                )),
                other => panic!("unexpected action {other}"),
            }
        })
    }
}

struct Policy {
    mode: String,
    trace: Trace,
}

impl ToolAuthorizer for Policy {
    fn authorize(
        &self,
        request: ToolAuthorizationRequest,
        _cancel: CancellationToken,
    ) -> AuthorizationFuture {
        self.trace.lock().unwrap().push(json!([
            "authorize",
            request.arguments,
            request.registration_id.as_str()
        ]));
        let allow = self.mode != "deny";
        Box::pin(async move {
            Ok(if allow {
                AuthorizationDecision::Allow {
                    policy_ref: PolicyReference::new("fixture-policy").unwrap(),
                    permission_ref: PermissionReference::new("fixture-approval").unwrap(),
                    permission_scope: PermissionScope::new("fixture-scope").unwrap(),
                    scoped_grant_ref: None,
                    registration_id: request.registration_id,
                    capability: request.capability,
                    evidence_health_generation: request.evidence_health.generation(),
                }
            } else {
                AuthorizationDecision::Deny {
                    stable_code: "fixture_denied".into(),
                    redacted_reason: "Fixture policy denied the call.".into(),
                }
            })
        })
    }
}

struct Hooks {
    policy: String,
    action: String,
    trace: Trace,
}

impl AgentHooks for Hooks {
    fn before_tool_call(
        &self,
        ctx: BeforeToolCallContext,
    ) -> Pin<Box<dyn Future<Output = BeforeToolCallResult> + Send>> {
        self.trace
            .lock()
            .unwrap()
            .push(json!(["observe", ctx.tool_call_id, ctx.args]));
        let veto = self.policy == "veto";
        Box::pin(async move {
            if veto {
                BeforeToolCallResult::Deny {
                    reason: "Fixture veto blocked the call.".into(),
                }
            } else {
                BeforeToolCallResult::Continue
            }
        })
    }

    fn after_tool_call(
        &self,
        ctx: AfterToolCallContext,
    ) -> Pin<Box<dyn Future<Output = AfterToolCallResult> + Send>> {
        self.trace.lock().unwrap().push(json!([
            "after",
            ctx.tool_call_id,
            ctx.result.is_error,
            ctx.result.content
        ]));
        let recover = self.action == "throw";
        Box::pin(async move {
            if recover {
                AfterToolCallResult::Replace(result::ok(text("fixture recovered"), Value::Null))
            } else {
                AfterToolCallResult::Keep
            }
        })
    }
}

fn model(route: &fixture_route::Route, strict: Option<bool>, images: bool) -> ModelInfo {
    let api = route.api.parse().unwrap();
    let model = ModelInfo::new(
        &route.model,
        &route.model,
        api,
        ModelCapabilities::new(128_000, 4096).with_images(images),
    );
    let Some(strict) = strict else { return model };
    let sources = OpenAiResponsesSourceCompat {
        supports_strict_mode: Some(strict),
        ..Default::default()
    };
    let responses = OpenAiResponsesCompat {
        source: sources.clone(),
        ..Default::default()
    };
    let compat = match api {
        WireApi::OpenAiCompletions => WireCompat::OpenAiCompletions(OpenAiCompletionsCompat {
            strict_tool_schema: strict,
            ..Default::default()
        }),
        WireApi::OpenAiResponses => WireCompat::OpenAiResponses(responses),
        WireApi::AzureOpenAiResponses => WireCompat::AzureOpenAiResponses(responses),
        WireApi::OpenAiCodexResponses => {
            WireCompat::OpenAiCodexResponses(OpenAiCodexResponsesCompat {
                source: sources,
                ..Default::default()
            })
        }
        WireApi::AnthropicMessages => WireCompat::AnthropicMessages(AnthropicMessagesCompat {
            supports_strict_tools: strict,
            ..Default::default()
        }),
        WireApi::BedrockConverseStream => {
            WireCompat::BedrockConverseStream(BedrockConverseStreamCompat {
                supports_strict_tools: strict,
            })
        }
        WireApi::MistralConversations => {
            WireCompat::MistralConversationsConfigured(MistralConversationsCompat {
                supports_strict_mode: Some(strict),
                ..Default::default()
            })
        }
        WireApi::GoogleGenerativeAi | WireApi::GoogleVertex => {
            let mut configured = opi_ai::catalog::CatalogModel::parse(
                &route.provider,
                &json!({
                    "id": route.model, "name": route.model, "api": route.api, "type": "chat",
                    "provider": route.provider, "baseUrl": route.base, "reasoning": false,
                    "input": ["text"], "contextWindow": 128_000, "maxTokens": 4096,
                    "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
                    "compat": {"supportsStrictMode": strict},
                }),
            )
            .unwrap()
            .to_chat_model_info()
            .unwrap();
            // The route fixture owns endpoint selection for both versions.
            configured.base_url = None;
            return configured;
        }
        _ => return model,
    };
    model.with_compat(compat).unwrap()
}

async fn observe(case: Case) -> Value {
    let trace: Trace = Default::default();
    let def = &case.definition;
    let model = model(&case.route, case.compat_strict, case.action == "image");
    if let Some(choice) = &case.direct {
        assert_eq!(choice, "none");
        let mut options = BedrockOptions::default();
        options.tool_choice = Some(BedrockToolChoice::None_);
        let adapter =
            BedrockProvider::new(Some(case.route.base.clone()), Arc::new(HttpClient::new()))
                .with_models(vec![model])
                .with_native_options(options);
        let context = normalize_context(Context {
            system_prompt: None,
            messages: vec![Message::User(UserMessage {
                content: vec![InputContent::Text {
                    text: "Run the fixture lookup.".into(),
                }],
                timestamp_ms: 1,
            })],
            tools: vec![def.clone()],
        })
        .unwrap();
        let request = Request {
            model: case.route.model,
            context,
            projection: Default::default(),
            transport: Default::default(),
            max_tokens: Some(128),
            temperature: None,
            sampling_params: Default::default(),
            thinking: Default::default(),
            stop_sequences: vec![],
            metadata: None,
            cancel: CancellationToken::new(),
            timeout: None,
            extra_headers: vec![],
            cache_retention: opi_ai::provider::CacheRetention::None,
            session_id: None,
            telemetry_context: None,
            callbacks: Default::default(),
        };
        let auth = ResolvedAuth {
            scheme: AuthScheme::AwsSigV4(
                AwsSigV4Credentials::new(
                    "Q05FIXTUREACCESS".into(),
                    "q05-fixture-secret".into(),
                    "us-west-2",
                )
                .with_session_token(Some("q05-fixture-session".into())),
            ),
            secret: case.route.key.into(),
            account_id: None,
            env: Default::default(),
            base_url: None,
            provenance: Default::default(),
        };
        let mut stream = adapter.stream_simple(request, auth);
        let mut events = Vec::new();
        let mut error = None;
        while let Some(event) = stream.next().await {
            match event {
                Ok(event) => events.push(json!(["stream", event])),
                Err(err) => error = Some(err.to_string()),
            }
        }
        return json!({"id": case.id, "trace": events, "history": [], "failure": error});
    }
    let (models, _) = case.route.register_model(model);
    let registration = |def: &ToolDef, index| {
        let implementation = Arc::new(Lookup {
            definition: def.clone(),
            action: case.action.clone(),
            trace: trace.clone(),
        });
        RegisteredTool::new(
            RegistrationId::new(format!("fixture-{index}")),
            def.name.clone(),
            ToolOrigin::Embedder {
                embedder_id: "schema-replay".into(),
            },
            CapabilityIdentity::new("fixture.lookup").unwrap(),
            def.clone(),
            implementation,
        )
    };
    let definitions = || {
        std::iter::once(def)
            .chain(&case.also)
            .enumerate()
            .map(|(index, tool)| registration(tool, index))
            .collect::<Vec<_>>()
    };
    let policy = Arc::new(Policy {
        mode: case.policy.clone(),
        trace: trace.clone(),
    });
    let agent = Agent::new(
        Arc::new(models),
        if case.install == "duplicate" {
            definitions()
        } else {
            vec![]
        },
        Some(policy.clone()),
        format!("{}:{}", case.route.provider, case.route.model),
        Some("Only the fixture lookup is allowed.".into()),
        InferenceConfig {
            max_tokens: Some(128),
            ..Default::default()
        },
        Default::default(),
        Box::new(Hooks {
            policy: case.policy.clone(),
            action: case.action.clone(),
            trace: trace.clone(),
        }),
    );
    let mut agent = match agent {
        Ok(agent) => agent,
        Err(error) => {
            return json!({"id": case.id, "registration_error": error.to_string(), "trace": [], "history": []});
        }
    };
    if case.install == "replace" {
        let mut old = def.clone();
        old.description = "original registration".into();
        old.input_schema = json!({"type":"object","properties":{"value":{"type":"string"}}});
        agent
            .set_tools(vec![registration(&old, 9)], policy.clone())
            .unwrap();
    }
    agent.set_tools(definitions(), policy).unwrap();
    let rejected_replacement = if case.install == "reject-replacement" {
        Some(
            agent
                .set_tools(
                    ["Rejected replacement A", "Rejected replacement B"]
                        .iter()
                        .enumerate()
                        .map(|(index, label)| {
                            let mut attempted = def.clone();
                            attempted.description = (*label).into();
                            registration(&attempted, 7 + index)
                        })
                        .collect(),
                    Arc::new(Policy {
                        mode: "deny".into(),
                        trace: trace.clone(),
                    }),
                )
                .unwrap_err()
                .to_string(),
        )
    } else {
        None
    };
    let events = trace.clone();
    let _listener = agent.subscribe(Box::new(move |event| {
        events.lock().unwrap().push(json!(["event", event]));
    }));
    let run = agent.prompt("Run the fixture lookup.").await;
    let trace = trace.lock().unwrap();
    json!({
        "id": case.id,
        "registration_error": null,
        "rejected_replacement": rejected_replacement,
        "definitions": agent.tool_definitions_snapshot(),
        "trace": *trace,
        "history": agent.messages_snapshot(),
        "failure": run.error().map(ToString::to_string),
    })
}

#[tokio::main]
async fn main() -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    for line in io::stdin().lock().lines() {
        let case = serde_json::from_str(&line?).expect("read paired scenario");
        writeln!(stdout, "{}", observe(case).await)?;
        stdout.flush()?;
    }
    Ok(())
}
