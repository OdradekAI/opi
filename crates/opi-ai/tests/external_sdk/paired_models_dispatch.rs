//! Drive the public SDK against the same peer and case manifest as Pi.

use std::io::{Write, stdout};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use opi_ai::api::openai_completions::{
    OpenAiCompletionsChatApi, OpenAiCompletionsOptions, OpenAiToolChoice,
};
use opi_ai::api::openai_responses::{
    OpenAiResponsesChatApi, OpenAiResponsesOptions, ResponsesServiceTier, ResponsesToolChoice,
};
use opi_ai::auth::{
    AuthContext, AuthContextError, AuthResolver, AuthScheme, ResolvedAuth, ResolvedChatAuth,
};
use opi_ai::callbacks::{CallbackError, RequestCallbacks};
use opi_ai::catalog::CatalogModel;
use opi_ai::credential::{
    BoxAuthFuture, Credential, CredentialSource, CredentialStore, CredentialStoreError,
};
use opi_ai::http::HttpClient;
use opi_ai::message::{
    AssistantContent, AssistantMessage, InputContent, Message, OutputContent, ToolCall, ToolDef,
    ToolResultMessage, UserMessage,
};
use opi_ai::provider::{CacheRetention, ProviderError};
use opi_ai::providers::collection::{BuiltinOverrides, register_builtin};
use opi_ai::providers::openai::OpenAiChatProvider;
use opi_ai::providers::openai_responses::OpenAiResponsesProvider;
use opi_ai::stream::{CallFailure, StopReason, Usage};
use opi_ai::test_support::base_assistant;
use opi_ai::transcript::{
    Context, SystemMessage, ToolReference, TranscriptContext, normalize_context,
};
use opi_ai::{
    AuthProvenanceSource, ChatApiHandle, ChatModelRecord, InMemoryCredentialStore, ModelInfo,
    Models, SimpleOptions, SimpleToolChoice, WireApi,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Notify;

use super::fixtures::{base_request, message_text};

type Trace = Arc<Mutex<Vec<String>>>;

#[derive(Deserialize)]
struct Suite {
    cases: Vec<Case>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase")]
enum Entry {
    Stream,
    Complete,
    StreamSimple,
    CompleteSimple,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Case {
    id: String,
    provider: String,
    entry: Entry,
    wire: Option<String>,
    model: Option<String>,
    tools: Option<String>,
    choice: Option<String>,
    temperature: Option<f64>,
    max_tokens: Option<u64>,
    tier: Option<String>,
    auth: Option<String>,
    failure: Option<String>,
    anchor: Option<u32>,
    window: Option<u64>,
    output: Option<u64>,
    #[serde(default)]
    require_tools_with_history: bool,
    #[serde(default)]
    eager: bool,
}

#[derive(Clone, Copy)]
struct Selection<'a> {
    provider: &'a str,
    wire: WireApi,
    model: &'a str,
}

fn record_info(selection: Selection<'_>, origin: &str, case: Option<&Case>) -> ModelInfo {
    let mut compat = json!({"supportsMidConvoSystemMessages": false});
    if selection.wire == WireApi::OpenAiCompletions {
        compat["supportsStore"] = json!(true);
        compat["maxTokensField"] = json!("max_completion_tokens");
        compat["requiresToolsWithToolHistory"] =
            json!(case.is_some_and(|case| case.require_tools_with_history));
    }
    CatalogModel::parse(
        selection.provider,
        &json!({
            "type":"chat", "id": selection.model, "name":"Dispatch fixture",
            "provider":selection.provider, "api":selection.wire.as_str(),
            "baseUrl":format!("{origin}/{}/v1", selection.provider),
            "input":["text"], "reasoning":false,
            "contextWindow":case.and_then(|case| case.window).unwrap_or(100_000),
            "maxTokens":case.and_then(|case| case.output).unwrap_or(4_096),
            "cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},
            "compat":compat, "headers":{"x-layer":"model","x-drop":"discard","x-model":"declared"}
        }),
    )
    .unwrap()
    .to_chat_model_info()
    .unwrap()
}

fn user(text: &str, timestamp_ms: i64) -> Message {
    Message::User(UserMessage {
        content: vec![InputContent::Text { text: text.into() }],
        timestamp_ms,
    })
}

fn tool(name: &str, description: &str, field: &str) -> ToolDef {
    ToolDef {
        name: name.into(),
        description: description.into(),
        input_schema: json!({
            "type":"object", "properties":{(field):{"type":"string"}},
            "required":[field], "additionalProperties":false
        }),
        constrained_sampling: None,
    }
}

fn context(case: &Case, selection: Selection<'_>) -> TranscriptContext {
    let mut context = Context {
        messages: vec![user("Dispatch this", 1)],
        ..Default::default()
    };
    match (case.anchor, case.tools.as_deref()) {
        (Some(anchor), _) => {
            let mut prior = base_assistant();
            prior.provider = selection.provider.into();
            prior.model = selection.model.into();
            prior.wire = Some(selection.wire);
            prior.api = opi_ai::ApiKind::OpenAi;
            prior.timestamp_ms = 2;
            prior.content = vec![AssistantContent::Text {
                text: "Prior reply".into(),
                signature: None,
            }];
            prior.usage = Usage::reported(anchor, 0, 0, 0, None, None)
                .with_total_tokens(Some(u64::from(anchor)));
            context.messages.push(Message::Assistant(prior));
        }
        (_, Some("delta")) => {
            context.system_prompt = Some("Initial policy".into());
            context.tools = vec![
                tool("retired", "Remove this", "old"),
                tool("lookup", "Old lookup", "old"),
            ];
            context.messages.push(Message::System(SystemMessage {
                content: "Revised policy".into(),
                tools_removed: vec![ToolReference {
                    name: "retired".into(),
                }],
                tools_added: vec![
                    tool("lookup", "Current lookup", "sku"),
                    tool("summarize", "Summarize this", "source"),
                ],
                timestamp_ms: 2,
                ..Default::default()
            }));
            context.messages.push(user("Use the current tools", 3));
        }
        (_, Some("base")) => context.tools = vec![tool("lookup", "Current lookup", "sku")],
        (_, Some("history")) => {
            let mut prior = base_assistant();
            prior.provider = selection.provider.into();
            prior.model = selection.model.into();
            prior.wire = Some(selection.wire);
            prior.api = opi_ai::ApiKind::OpenAi;
            prior.stop_reason = StopReason::ToolUse;
            prior.timestamp_ms = 2;
            prior.content = vec![AssistantContent::ToolCall {
                tool_call: ToolCall {
                    id: "call_prior".into(),
                    name: "retired".into(),
                    arguments: r#"{"old":"x"}"#.into(),
                    namespace: None,
                    arguments_error: None,
                    signature: None,
                },
            }];
            context.messages.push(Message::Assistant(prior));
            context
                .messages
                .push(Message::ToolResult(ToolResultMessage {
                    tool_call_id: "call_prior".into(),
                    tool_name: "retired".into(),
                    content: vec![OutputContent::Text {
                        text: "Prior tool result".into(),
                    }],
                    details: None,
                    is_error: false,
                    not_executed: None,
                    truncated: false,
                    timestamp_ms: 3,
                }));
        }
        _ => {}
    }
    normalize_context(context).unwrap()
}

struct FixtureAuth {
    provider: &'static str,
    trace: Trace,
    entered: Arc<Notify>,
    hold: bool,
}

impl AuthResolver for FixtureAuth {
    fn resolve(&self) -> BoxAuthFuture<'_, Result<ResolvedAuth, ProviderError>> {
        Box::pin(async move {
            self.trace.lock().unwrap().push("auth".into());
            self.entered.notify_one();
            if self.hold {
                std::future::pending::<()>().await;
            }
            Ok(ResolvedAuth {
                scheme: AuthScheme::Bearer,
                secret: format!("synthetic-{}", self.provider).into(),
                env: Default::default(),
                base_url: None,
                account_id: None,
                provenance: Default::default(),
            })
        })
    }

    fn resolve_scoped_chat<'a>(
        &'a self,
        _model: Option<&'a ModelInfo>,
        _env: &'a opi_ai::auth::AuthEnv,
    ) -> BoxAuthFuture<'a, Result<ResolvedChatAuth, ProviderError>> {
        Box::pin(async move {
            Ok(ResolvedChatAuth::new(
                self.resolve().await?,
                vec![
                    ("X-Layer".into(), Some("resolver".into())),
                    ("x-resolver".into(), Some(self.provider.into())),
                ],
            ))
        })
    }
}

struct FixtureContext {
    trace: Trace,
    ambient: bool,
}

impl AuthContext for FixtureContext {
    fn env(&self, name: &str) -> Result<Option<String>, AuthContextError> {
        if name != "OPENAI_API_KEY" {
            return Ok(None);
        }
        self.trace.lock().unwrap().push("ambient".into());
        Ok(self.ambient.then(|| "synthetic-ambient".to_owned()))
    }

    fn file_exists(&self, _path: &str) -> Result<bool, AuthContextError> {
        Ok(false)
    }
}

struct FixtureStore {
    base: InMemoryCredentialStore,
    trace: Trace,
}

impl CredentialStore for FixtureStore {
    fn read<'a>(
        &'a self,
        id: &'a str,
    ) -> BoxAuthFuture<'a, Result<Option<Credential>, CredentialStoreError>> {
        if id == "openai" {
            self.trace.lock().unwrap().push("store".into());
        }
        self.base.read(id)
    }

    fn write<'a>(
        &'a self,
        id: &'a str,
        credential: &'a Credential,
    ) -> BoxAuthFuture<'a, Result<(), CredentialStoreError>> {
        self.base.write(id, credential)
    }

    fn delete<'a>(&'a self, id: &'a str) -> BoxAuthFuture<'a, Result<(), CredentialStoreError>> {
        self.base.delete(id)
    }

    fn probe<'a>(&'a self, id: &'a str) -> BoxAuthFuture<'a, CredentialSource> {
        self.base.probe(id)
    }
}

fn typed_chat(
    models: &mut Models,
    origin: &str,
    auth: Arc<FixtureAuth>,
    client: Arc<HttpClient>,
) -> ChatApiHandle<OpenAiCompletionsOptions> {
    let model = record_info(
        Selection {
            provider: auth.provider,
            wire: WireApi::OpenAiCompletions,
            model: "gpt-4o-mini",
        },
        origin,
        None,
    );
    let provider = OpenAiChatProvider::for_route(
        model.base_url.clone(),
        auth.provider.into(),
        Default::default(),
        vec![model.clone()],
        client,
    );
    models
        .register_chat_api(
            Arc::new(OpenAiCompletionsChatApi::new(Arc::new(provider), model).unwrap()),
            auth,
            AuthProvenanceSource::Static,
        )
        .unwrap()
}

fn typed_responses(
    models: &mut Models,
    origin: &str,
    auth: Arc<FixtureAuth>,
    client: Arc<HttpClient>,
) -> ChatApiHandle<OpenAiResponsesOptions> {
    let model = record_info(
        Selection {
            provider: auth.provider,
            wire: WireApi::OpenAiResponses,
            model: "gpt-4.1-mini",
        },
        origin,
        None,
    );
    let provider = OpenAiResponsesProvider::for_route(
        model.base_url.clone(),
        auth.provider.into(),
        Default::default(),
        vec![model.clone()],
        client,
    );
    models
        .register_chat_api(
            Arc::new(OpenAiResponsesChatApi::new(Arc::new(provider), model).unwrap()),
            auth,
            AuthProvenanceSource::Static,
        )
        .unwrap()
}

fn callbacks(case: &Case, trace: Trace, payload: Arc<Notify>) -> RequestCallbacks {
    let header_trace = trace.clone();
    let payload_trace = trace.clone();
    let failure = case.failure.clone();
    let deny_payload = case.failure.as_deref() == Some("payload");
    RequestCallbacks::new()
        .with_chat_headers(vec![
            ("x-layer".into(), Some("call".into())),
            ("X-Drop".into(), None),
            ("x-dispatch-case".into(), Some(case.id.clone())),
        ])
        .with_chat_header_transform(move |mut headers| {
            header_trace.lock().unwrap().push("headers".into());
            if failure.as_deref() == Some("headers") {
                return std::future::ready(Err(CallbackError::new("fixture-header-denied")));
            }
            let layer = headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("x-layer"))
                .and_then(|(_, value)| value.clone());
            headers.push(("x-transformed".into(), layer));
            if failure.as_deref() == Some("protected") {
                headers.push((
                    "authorization".into(),
                    Some("Bearer synthetic-override".into()),
                ));
            }
            std::future::ready(Ok(headers))
        })
        .with_on_payload(Arc::new(move |body| {
            payload_trace.lock().unwrap().push("payload".into());
            payload.notify_one();
            if deny_payload {
                return Err(CallbackError::new("fixture-payload-denied"));
            }
            let mut body = body.clone();
            body["user"] = json!("fixture-transformed-payload");
            Ok(Some(body))
        }))
        .with_on_response(Arc::new(move |status, _| {
            trace.lock().unwrap().push(format!("response:{status}"));
            Ok(())
        }))
}

fn summarize(result: &Result<AssistantMessage, CallFailure>) -> Value {
    let (outcome, message, cause) = match result {
        Ok(message) => ("ok", message, None),
        Err(error) => (
            "typedError",
            error.message(),
            Some(error.cause().to_string()),
        ),
    };
    json!({
        "outcome":outcome, "provider":message.provider, "model":message.model,
        "wire":message.wire.map(WireApi::as_str), "apiKind":message.api,
        "stop":message.stop_reason.as_str(), "text":message_text(message),
        "responseId":message.response_id, "error":message.error_message, "cause":cause,
        "usage":[message.usage.input_tokens, message.usage.output_tokens,
            message.usage.cache_read_tokens, message.usage.cache_write_tokens],
        "usageReported":message.usage.reported
    })
}

async fn observe(case: &Case, origin: &str) -> Value {
    let selection = Selection {
        provider: &case.provider,
        wire: if case.wire.as_deref() == Some("responses") {
            WireApi::OpenAiResponses
        } else {
            WireApi::OpenAiCompletions
        },
        model: case.model.as_deref().unwrap_or(
            if case.provider == "dispatch-a" && case.wire.as_deref() == Some("responses") {
                "gpt-4.1-mini"
            } else {
                "gpt-4o-mini"
            },
        ),
    };
    let trace = Trace::default();
    let auth_entered = Arc::new(Notify::new());
    let payload_entered = Arc::new(Notify::new());
    let host = Arc::new(FixtureContext {
        trace: trace.clone(),
        ambient: case.auth.as_deref() != Some("missing"),
    });
    let store = Arc::new(FixtureStore {
        trace: trace.clone(),
        base: InMemoryCredentialStore::new(),
    });
    let client = Arc::new(HttpClient::new());
    let mut models = Models::new();
    if case.provider == "openai" {
        if matches!(case.auth.as_deref(), Some("stored" | "explicit")) {
            store
                .write("openai", &Credential::ApiKey("synthetic-stored".into()))
                .await
                .unwrap();
        }
        models.set_credential_store(store);
        models.set_auth_context(host.clone());
        register_builtin(
            &mut models,
            host,
            client.clone(),
            &BuiltinOverrides::default(),
        )
        .unwrap();
    }
    let auth = |provider| {
        Arc::new(FixtureAuth {
            provider,
            trace: trace.clone(),
            entered: auth_entered.clone(),
            hold: case.failure.as_deref() == Some("authCancelled"),
        })
    };
    let a = auth("dispatch-a");
    let chat = typed_chat(&mut models, origin, a.clone(), client.clone());
    let responses = typed_responses(&mut models, origin, a, client.clone());
    // The shared Completions API is registered again for a different provider.
    let _other_chat = typed_chat(&mut models, origin, auth("dispatch-b"), client);

    let info = record_info(selection, origin, Some(case));
    let catalog_member = models
        .get_model(selection.provider, selection.model)
        .is_some_and(|item| item.wire_api == selection.wire);
    let record = ChatModelRecord::new(selection.provider, info);
    let mut request = base_request(selection.model);
    request.context = context(case, selection);
    request.callbacks = callbacks(case, trace.clone(), payload_entered.clone());
    request.max_tokens = case.max_tokens;
    request.temperature = case.temperature;
    request.cache_retention = CacheRetention::Disabled;
    if matches!(case.auth.as_deref(), Some("scoped" | "stored" | "explicit")) {
        request =
            request.with_auth_env([("OPENAI_API_KEY".into(), "synthetic-scoped".into())].into());
    }
    if case.auth.as_deref() == Some("explicit") {
        request = request.with_auth_api_key("synthetic-explicit".into());
    }
    let cancel = request.cancel.clone();
    if case.failure.as_deref() == Some("preCancelled") {
        cancel.cancel();
    }
    let mut simple = SimpleOptions::default();
    if case.choice.as_deref() == Some("none") {
        simple.tool_choice = Some(SimpleToolChoice::None);
        simple.temperature = case.temperature;
        simple.max_tokens = case.max_tokens;
        // Exercise neutral option precedence over the base request.
        request.temperature = Some(0.75);
        request.max_tokens = Some(999);
    }
    let mut chat_options = OpenAiCompletionsOptions::default();
    let mut response_options = OpenAiResponsesOptions::default();
    if case.choice.as_deref() == Some("named") {
        chat_options.tool_choice = Some(OpenAiToolChoice::Named("lookup".into()));
        response_options.tool_choice = Some(ResponsesToolChoice::Named("lookup".into()));
    }
    if case.tier.as_deref() == Some("flex") {
        response_options.service_tier = Some(ResponsesServiceTier::Flex);
    }
    let mut events = Vec::new();
    let result = match case.entry {
        Entry::Complete if selection.wire == WireApi::OpenAiCompletions => {
            models
                .complete(record, request, chat.options(chat_options))
                .await
        }
        Entry::Complete => {
            models
                .complete(record, request, responses.options(response_options))
                .await
        }
        Entry::CompleteSimple => models.complete_simple(record, request, simple).await,
        Entry::Stream | Entry::StreamSimple => {
            let mut stream = match (case.entry, selection.wire) {
                (Entry::StreamSimple, _) => models.stream_simple(record, request, simple),
                (_, WireApi::OpenAiCompletions) => {
                    models.stream(record, request, chat.options(chat_options))
                }
                _ => models.stream(record, request, responses.options(response_options)),
            };
            if case.failure.as_deref() == Some("authCancelled") {
                auth_entered.notified().await;
                cancel.cancel();
            }
            if case.eager {
                payload_entered.notified().await;
            }
            while let Some(item) = stream.next().await {
                let event =
                    item.map_or_else(|_| json!("error"), |event| json!(event)["type"].clone());
                events.push(event);
            }
            stream.result_after_cleanup().await
        }
    };
    trace.lock().unwrap().push("settled".into());
    let trace = trace.lock().unwrap().clone();
    json!({
        "id":case.id, "trace":trace, "events":events, "result":summarize(&result),
        "catalogMember":catalog_member, "eager":case.eager,
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "paired fixture is driven by replay_models_dispatch.py"]
async fn observe_models_dispatch() {
    let origin = std::env::var("OPI_MODELS_DISPATCH_ORIGIN").unwrap();
    let url = url::Url::parse(&origin).unwrap();
    assert_eq!(url.host_str(), Some("127.0.0.1"));
    assert_eq!(url.scheme(), "http");
    let path = std::env::var_os("OPI_MODELS_DISPATCH_CASES").unwrap();
    let suite: Suite = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    for case in suite.cases {
        match tokio::time::timeout(Duration::from_secs(8), observe(&case, &origin)).await {
            Ok(row) => println!("MODELS_DISPATCH {row}"),
            Err(_) => println!("MODELS_DISPATCH {}", json!({"id":case.id,"timeout":true})),
        }
        stdout().flush().unwrap();
    }
}
