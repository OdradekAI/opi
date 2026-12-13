//! Observe the Copilot header policy through the public SDK and a loopback peer.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use opi_ai::api::github_copilot_headers::{
    CopilotInitiator, build_copilot_dynamic_headers, has_copilot_vision_input,
    infer_copilot_initiator,
};
use opi_ai::auth::{
    AuthProvenanceSource, AuthScheme, Credential, CredentialStore, StaticAuthResolver,
};
use opi_ai::callbacks::RequestCallbacks;
use opi_ai::http::HttpClient;
use opi_ai::identity::{ClientIdentity, UserAgentMode};
use opi_ai::message::Message;
use opi_ai::provider::{CacheRetention, ProviderError};
use opi_ai::providers::collection::{BuiltinOverrides, register_builtin};
use opi_ai::providers::{
    anthropic::AnthropicProvider, openai::OpenAiChatProvider,
    openai_responses::OpenAiResponsesProvider,
};
use opi_ai::transcript::{Context, normalize_context};
use opi_ai::{
    ChatModelRecord, InMemoryCredentialStore, ModelCapabilities, ModelInfo, Models, Provider,
    ProviderHeaders, SimpleOptions, WireApi, WireCompat,
};
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer};

use super::fixtures::{
    OwnedRecordingContext, anthropic_text_sse, base_request, message_text, sse_template,
    user_request,
};
use super::paired_transcript::history;

const PROVIDER: &str = "github-copilot";
const ENV: &str = "COPILOT_GITHUB_TOKEN";
const TOKEN: &str = "synthetic-copilot-env";
const ACCESS: &str = "tid=synthetic-headers;proxy-ep=proxy.copilot-fixture.invalid;";

fn transcript(fixture: &Value, spec: &Value, api: &str, model: &str) -> Context {
    let messages: Vec<_> = fixture["histories"][spec.as_str().unwrap()]
        .as_array()
        .unwrap()
        .iter()
        .map(|key| {
            let mut message = fixture["messages"][key.as_str().unwrap()].clone();
            if message["role"] == "assistant" {
                message["api"] = json!(api);
                message["provider"] = json!(PROVIDER);
                message["model"] = json!(model);
            }
            message
        })
        .collect();
    history(&json!({"messages":messages}), &fixture["tools"])
}

fn helpers(fixture: &Value) -> Value {
    let infer: fn(&[Message]) -> CopilotInitiator = infer_copilot_initiator;
    let vision: fn(&[Message]) -> bool = has_copilot_vision_input;
    let api = "openai-completions";
    let model = fixture["models"][api].as_str().unwrap();
    fixture["histories"]
        .as_object()
        .unwrap()
        .keys()
        .map(|key| {
            let context = transcript(fixture, &json!(key), api, model);
            let history = &context.messages;
            let with_vision: Vec<(String, String)> = build_copilot_dynamic_headers(history, true);
            (
                key.clone(),
                json!({"initiator":infer(history).as_str(), "vision": vision(history),
                    "withVision":with_vision, "withoutVision":build_copilot_dynamic_headers(history, false)}),
            )
        })
        .collect()
}

fn headers(source: &Value) -> Vec<(String, Option<String>)> {
    source
        .as_object()
        .into_iter()
        .flatten()
        .map(|(name, value)| (name.clone(), value.as_str().map(str::to_owned)))
        .collect()
}

type Trace = Arc<Mutex<Vec<Value>>>;

fn mark(trace: &Trace, phase: &str, value: impl serde::Serialize) {
    trace.lock().unwrap().push(json!([phase, value]));
}

fn direct_model(
    model: &ModelInfo,
    base: String,
    client: &Arc<HttpClient>,
    explicit: bool,
    headers: ProviderHeaders,
) -> Box<dyn Provider> {
    let models = vec![model.clone()];
    match model.wire_api {
        WireApi::OpenAiCompletions => {
            let route = OpenAiChatProvider::for_route(
                Some(base),
                PROVIDER.into(),
                headers,
                models,
                client.clone(),
            );
            Box::new(if explicit {
                route.with_copilot_initiator()
            } else {
                route
            })
        }
        WireApi::OpenAiResponses => {
            let route = OpenAiResponsesProvider::for_route(
                Some(base),
                PROVIDER.into(),
                headers,
                models,
                client.clone(),
            );
            Box::new(if explicit {
                route.with_copilot_headers()
            } else {
                route
            })
        }
        WireApi::AnthropicMessages => {
            let route = AnthropicProvider::for_route(
                PROVIDER.into(),
                models,
                Some(base),
                headers,
                client.clone(),
                false,
            );
            Box::new(if explicit {
                route.with_copilot_headers()
            } else {
                route
            })
        }
        wire => panic!("unexpected wire {wire}"),
    }
}

async fn observe(case: &Value, fixture: &Value, peer: &str, client: &Arc<HttpClient>) -> Value {
    let id = case["id"].as_str().unwrap();
    let api = case["api"].as_str().unwrap();
    let name = fixture["models"][api].as_str().unwrap();
    let auth = case["auth"].as_str().unwrap_or("env");
    let base = format!("{peer}/{id}");
    let store = Arc::new(InMemoryCredentialStore::new());
    if auth == "oauth" {
        store
            .write(
                PROVIDER,
                &Credential::OAuthToken {
                    access: ACCESS.into(),
                    refresh: "synthetic-copilot-refresh".into(),
                    expires_at: Some(time::OffsetDateTime::now_utc() + Duration::from_secs(3600)),
                    base_url: Some(format!("{base}/account")),
                    account_id: None,
                    client_id: None,
                    enterprise_domain: None,
                    available_model_ids: None,
                    available_classifier_model_ids: None,
                    scopes: None,
                },
            )
            .await
            .unwrap();
    }
    let environment = if auth == "missing" {
        &[][..]
    } else {
        &[(ENV, TOKEN)][..]
    };
    let env = OwnedRecordingContext::new(environment);
    let mut models = Models::new();
    models.set_credential_store(store.clone());
    let reads = store.read_count();
    register_builtin(
        &mut models,
        env.clone(),
        client.clone(),
        &BuiltinOverrides::default(),
    )
    .unwrap();
    let mut model = models.get_model(PROVIDER, name).unwrap();
    assert_eq!(env.read_count(), 0, "factory looked up env before use");
    assert_eq!(
        store.read_count(),
        reads,
        "factory read stored auth before use"
    );
    assert_eq!(model.wire_api.to_string(), api);
    let original_base = model.base_url.clone();
    let original_headers = model.headers.clone();
    model.base_url = Some(base.clone());
    if let Some(native) = case["native"].as_bool() {
        match &mut model.compat {
            WireCompat::OpenAiCompletions(compat) => {
                compat.supports_mid_convo_system_messages = Some(native)
            }
            WireCompat::OpenAiResponses(compat) => {
                compat.source.supports_mid_convo_system_messages = Some(native)
            }
            WireCompat::AnthropicMessages(compat) => {
                compat.supports_mid_convo_system_messages = native
            }
            compat => panic!("unexpected compatibility {compat:?}"),
        }
    }
    if case["noImages"] == true {
        model.capabilities.supports_images = false;
    }
    if case["dropStatic"] == true {
        model.headers.clear();
    }
    model.headers.extend(headers(&case["modelHeaders"]));
    if case["transform"] == "ordinary" {
        model.headers.extend([
            ("x-flavor".into(), Some("model".into())),
            ("x-remove".into(), Some("model".into())),
        ]);
    }
    let direct = case["direct"].as_str();
    if let Some(kind) = direct {
        // Reuse the published model record, but register a single direct wire route.
        models = Models::new();
        models
            .register_route(
                direct_model(
                    &model,
                    base,
                    client,
                    kind == "explicit",
                    ProviderHeaders::default(),
                ),
                Arc::new(StaticAuthResolver::new(
                    AuthScheme::ApiKey,
                    TOKEN.to_owned().into(),
                )),
                AuthProvenanceSource::Static,
                Default::default(),
            )
            .unwrap();
    }

    let trace = Trace::default();
    let mut request = base_request(name);
    request.context = normalize_context(transcript(fixture, &case["history"], api, name)).unwrap();
    request.max_tokens = Some(96);
    request.cache_retention = CacheRetention::Disabled;
    if let Some(cache) = case["session"].as_str() {
        request.session_id = Some("fixture-session".into());
        if cache == "short" {
            request.cache_retention = CacheRetention::Short;
        }
    }
    request.timeout = Some(Duration::from_secs(8));
    let cancellation = request.cancel.clone();
    let cancel_on_response = case["cancel"] == "response";
    request.callbacks = RequestCallbacks::new()
        .with_chat_headers(headers(&case["headers"]))
        .with_on_payload(Arc::new({
            let trace = trace.clone();
            move |payload| {
                mark(&trace, "payload", payload);
                Ok(None)
            }
        }))
        .with_on_response(Arc::new({
            let trace = trace.clone();
            let cancellation = cancellation.clone();
            move |status, _| {
                mark(&trace, "response", status);
                if cancel_on_response {
                    cancellation.cancel();
                }
                Ok(())
            }
        }));
    if case["identity"] == true {
        models.set_chat_identity(Some(ClientIdentity {
            user_agent: Some(UserAgentMode::Custom("fixture-collection/1".into())),
            ..Default::default()
        }));
        request = request.with_client_identity(ClientIdentity {
            user_agent: Some(UserAgentMode::Custom("fixture-call/2".into())),
            ..Default::default()
        });
    }
    if case["transform"] == "assembled" {
        request.callbacks = request.callbacks.with_header_transform(Arc::new({
            let trace = trace.clone();
            move |values| {
                mark(&trace, "assembled", values);
                let mut output = values.to_vec();
                output.retain(|(name, _)| !name.eq_ignore_ascii_case("openai-intent"));
                output.push(("Copilot-Vision-Request".into(), "true".into()));
                Ok(output)
            }
        }));
    } else if let Some(mode) = case["transform"].as_str().map(str::to_owned) {
        request.callbacks = request.callbacks.with_chat_header_transform({
            let trace = trace.clone();
            move |mut values| {
                let trace = trace.clone();
                let mode = mode.clone();
                async move {
                    mark(&trace, "transform", &values);
                    if mode == "managed" {
                        values.push(("Openai-Intent".into(), Some("transform-intent".into())));
                    } else {
                        values.push(("x-transform".into(), Some("callback".into())));
                    }
                    Ok(values)
                }
            }
        });
    }
    if case["cancel"] == "before" {
        cancellation.cancel();
    }
    let mut stream = models.stream_simple(
        ChatModelRecord::new(PROVIDER, model),
        request,
        SimpleOptions {
            max_tokens: Some(96),
            ..Default::default()
        },
    );
    while let Some(event) = stream.next().await {
        match event {
            Ok(event) => mark(
                &trace,
                "event",
                &serde_json::to_value(event).unwrap()["type"],
            ),
            Err(_) => mark(&trace, "event", "error"),
        }
    }
    let (message, error, failure) = match stream.result_after_cleanup().await {
        Ok(message) => (message, None, None),
        Err(failure) => {
            let (message, cause) = failure.into_parts();
            let key = match &cause {
                ProviderError::AuthFailed(_) => "AuthFailed".into(),
                ProviderError::CredentialRevoked { .. } => "CredentialRevoked".into(),
                other => format!("{:?}", other.category()),
            };
            (message, Some(cause.to_string()), Some(key))
        }
    };
    let saved = store.read(PROVIDER).await.unwrap().is_some();
    json!({"id":id, "trace":*trace.lock().unwrap(), "failure":failure, "error":error,
        "stop":message.stop_reason.as_str(), "text":message_text(&message), "saved":saved,
        "provider":message.provider, "model":message.model,
        "usage":[message.usage.input_tokens,message.usage.output_tokens],
        "catalogBase":original_base, "catalogHeaders":original_headers})
}

#[tokio::test]
async fn copilot_header_opt_in_preserves_anthropic_alias_auth() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(sse_template(anthropic_text_sse()))
        .expect(1)
        .mount(&server)
        .await;
    let model = ModelInfo::new(
        "fixture",
        "Fixture",
        WireApi::AnthropicMessages,
        ModelCapabilities::new(10_000, 96),
    );
    let alias = "fixture-anthropic";
    let route = AnthropicProvider::for_route(
        alias.into(),
        vec![model.clone()],
        Some(server.uri()),
        ProviderHeaders::default(),
        Arc::new(HttpClient::new()),
        false,
    )
    .with_copilot_headers();
    let mut models = Models::new();
    models
        .register_route(
            Box::new(route),
            Arc::new(StaticAuthResolver::new(
                AuthScheme::ApiKey,
                TOKEN.to_owned().into(),
            )),
            AuthProvenanceSource::Static,
            Default::default(),
        )
        .unwrap();
    models
        .complete_simple(
            ChatModelRecord::new(alias, model),
            user_request("fixture", "Continue"),
            SimpleOptions::default(),
        )
        .await
        .unwrap();
    let requests = server.received_requests().await.unwrap();
    let request = &requests[0];
    assert_eq!(request.url.query(), None);
    assert_eq!(request.headers["x-api-key"], TOKEN);
    assert_eq!(request.headers["x-initiator"], "user");
    assert!(!request.headers.contains_key("authorization"));
    assert!(
        !request
            .headers
            .contains_key("anthropic-dangerous-direct-browser-access")
    );
}

#[tokio::test]
async fn copilot_dynamic_header_in_provider_defaults_fails_before_payload() {
    let server = MockServer::start().await;
    let client = Arc::new(HttpClient::new());
    for wire in [
        WireApi::OpenAiCompletions,
        WireApi::OpenAiResponses,
        WireApi::AnthropicMessages,
    ] {
        let model = ModelInfo::new(
            "fixture",
            "Fixture",
            wire,
            ModelCapabilities::new(10_000, 96),
        );
        let headers =
            ProviderHeaders::try_new(vec![("coPilot-VISION-request".into(), "true".into())])
                .unwrap();
        let route = direct_model(&model, server.uri(), &client, false, headers);
        let mut models = Models::new();
        models
            .register_route(
                route,
                Arc::new(StaticAuthResolver::new(
                    AuthScheme::Bearer,
                    TOKEN.to_owned().into(),
                )),
                AuthProvenanceSource::Static,
                Default::default(),
            )
            .unwrap();
        let mut request = user_request("fixture", "Continue");
        request.callbacks = RequestCallbacks::new().with_on_payload(Arc::new(|_| {
            panic!("invalid configured header reached payload")
        }));
        let failure = models
            .complete_simple(
                ChatModelRecord::new(PROVIDER, model),
                request,
                SimpleOptions::default(),
            )
            .await
            .unwrap_err();
        assert!(matches!(failure.cause(), ProviderError::RequestFailed(_)));
        assert!(
            failure
                .cause()
                .to_string()
                .contains("is derived from the GitHub Copilot transcript")
        );
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
#[ignore = "requires the pinned Pi Copilot comparison and a loopback peer"]
async fn observe_pi_1_6_1_copilot_headers() {
    let fixture: Value = serde_json::from_slice(
        &std::fs::read(std::env::var_os("OPI_COPILOT_FIXTURE").unwrap()).unwrap(),
    )
    .unwrap();
    let cases: Vec<Value> = serde_json::from_slice(
        &std::fs::read(std::env::var_os("OPI_COPILOT_CASES").unwrap()).unwrap(),
    )
    .unwrap();
    let peer = std::env::var("OPI_COPILOT_PEER").unwrap();
    let origin = url::Url::parse(&peer).unwrap();
    assert_eq!(origin.host_str(), Some("127.0.0.1"));
    assert_eq!(origin.scheme(), "http");
    assert_eq!(origin.origin().ascii_serialization(), peer);
    let client = Arc::new(HttpClient::new());
    let mut rows = Vec::new();
    for case in &cases {
        rows.push(observe(case, &fixture, &peer, &client).await);
    }
    println!(
        "COPILOT_HEADERS {}",
        json!({"rows":rows, "pure":helpers(&fixture)})
    );
}
