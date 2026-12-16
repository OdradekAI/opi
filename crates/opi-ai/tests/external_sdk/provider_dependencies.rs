//! Wire observations through the public Models facade and the pinned Pi SDKs.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU16, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use opi_ai::api::NativeOptions;
use opi_ai::api::anthropic::{AnthropicMessagesChatApi, AnthropicMessagesOptions};
use opi_ai::api::gemini::{GoogleGenerativeAiChatApi, GoogleGenerativeAiOptions};
use opi_ai::api::openai_completions::{OpenAiCompletionsChatApi, OpenAiCompletionsOptions};
use opi_ai::api::openai_responses::{OpenAiResponsesChatApi, OpenAiResponsesOptions};
use opi_ai::auth::{
    AuthContext, AuthContextError, AuthEnv, AuthResolver, AuthScheme, BoxAuthFuture, ResolvedAuth,
    ResolvedChatAuth, StaticAuthResolver,
};
use opi_ai::callbacks::RequestCallbacks;
use opi_ai::http::{HttpClient, HttpClientBuilder, ProxyConfig};
use opi_ai::message::{InputContent, Message, ToolDef, UserMessage};
use opi_ai::model_info::{ModelCapabilities, ModelInfo};
use opi_ai::models::ChatModelRecord;
use opi_ai::provider::{
    AttemptContext, CacheRetention, PayloadVariant, Provider, ProviderError, Request,
};
use opi_ai::providers::openai::CompatConfig;
use opi_ai::retry::AcquisitionPolicy;
use opi_ai::stream::{AssistantStreamEvent, CallFailure, ChatStream};
use opi_ai::transcript::{Context, normalize_context};
use opi_ai::types::model::{AnthropicMessagesCompat, WireCompat};
use opi_ai::types::tools::{ConstrainedSampling, StrictPreference};
use opi_ai::{AuthProvenanceSource, Models, WireApi};
use serde_json::{Value, json};
use tokio::sync::Notify;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::fixtures::{OwnedRecordingContext, base_request, message_text};

#[path = "provider_dependencies/anthropic_auth.rs"]
mod anthropic_auth;
#[path = "provider_dependencies/anthropic_federation_transport.rs"]
mod anthropic_federation_transport;
#[path = "provider_dependencies/anthropic_threads.rs"]
mod anthropic_threads;
#[path = "provider_dependencies/bedrock.rs"]
mod bedrock;
#[path = "provider_dependencies/bedrock_hosts.rs"]
mod bedrock_hosts;
#[path = "provider_dependencies/lazy_bedrock_oauth.rs"]
mod lazy_bedrock_oauth;
#[path = "provider_dependencies/lazy_responses.rs"]
mod lazy_responses;
#[path = "provider_dependencies/oauth_first_use.rs"]
mod oauth_first_use;
#[path = "provider_dependencies/opencode.rs"]
mod opencode;

const TOKEN: &str = "local-provider-key";
const RESOLVED_TOKEN: &str = "resolved-provider-key";
const CASES: &[&str] = &[
    "success",
    "forbidden",
    "retry",
    "retry_veto",
    "retry_delay_cap",
    "cut",
    "stream_error",
    "abort",
];
const FIXTURE: &str = include_str!("../data/pi-1.6.1-provider-wire.json");

fn loopback_listener() -> std::net::TcpListener {
    // Some hosts assign low dynamic ports that the pinned Node Fetch runtime
    // refuses. Select a listener above that range and share it across both sides.
    static NEXT: AtomicU16 = AtomicU16::new(0);
    const RANGE: u16 = 1024;
    (0..RANGE)
        .find_map(|_| {
            let port = 36_000 + NEXT.fetch_add(1, Ordering::Relaxed) % RANGE;
            match std::net::TcpListener::bind(("127.0.0.1", port)) {
                Ok(listener) => Some(listener),
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::AddrInUse | std::io::ErrorKind::PermissionDenied
                    ) =>
                {
                    None
                }
                Err(error) => panic!("cannot bind provider test listener: {error}"),
            }
        })
        .expect("a high loopback port")
}

async fn loopback_peer() -> MockServer {
    MockServer::builder()
        .listener(loopback_listener())
        .start()
        .await
}

fn pi_observer(name: &str) -> std::process::Command {
    let observer = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../scripts/pi-sdk-conformance/differential/tools/hosts")
        .join(name);
    let mut command = std::process::Command::new("node");
    command.arg(observer).env_clear();
    for name in ["PATH", "SystemRoot", "WINDIR", "TEMP", "TMP", "TMPDIR"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command
}

async fn observe(family: &str, wire: WireApi, provider_id: &str) {
    let fixture: Value = serde_json::from_str(FIXTURE).unwrap();
    let model_fixture = &fixture["providers"][family];
    let extra = match family {
        "anthropic" => &["strict", "abort_nonempty"][..],
        "chat" | "responses" => &["abort_nonempty"],
        "azure" => &[
            "azure_standard_query",
            "azure_rewritten_query",
            "azure_standard_chat_query",
            "abort_nonempty",
        ],
        "gemini" | "vertex" => &["blocked", "continuation", "native_tool"],
        _ => &[],
    };
    let mut cases: Vec<_> = if family == "bedrock" {
        bedrock::CASES.to_vec()
    } else {
        CASES.iter().chain(extra.iter()).copied().collect()
    };
    let wire_cases = match family {
        "azure" => fixture["azureResponsesCases"].clone(),
        "responses" => fixture["openAiResponsesCases"].clone(),
        _ => opencode::cases(&fixture["openCodeChat"], family),
    };
    if let Some(wire_cases) = wire_cases.as_object() {
        cases.extend(wire_cases.keys().map(String::as_str));
    }
    let snapshot = std::env::var_os("OPI_PI_PROVIDER_SNAPSHOT").map(PathBuf::from);
    let mut regressions = Vec::new();
    for cases in cases.chunks(12) {
        observe_cases(
            (family, wire, provider_id),
            (&fixture, model_fixture, &wire_cases),
            cases,
            snapshot.as_ref(),
            &mut regressions,
        )
        .await;
    }
    assert!(
        regressions.is_empty(),
        "{family}: {}",
        regressions.join("\n")
    );
}

async fn observe_cases(
    (family, wire, provider_id): (&str, WireApi, &str),
    (fixture, model_fixture, wire_cases): (&Value, &Value, &Value),
    cases: &[&str],
    snapshot: Option<&PathBuf>,
    regressions: &mut Vec<String>,
) {
    let mut observations = Vec::new();
    for &case in cases {
        let server = loopback_peer().await;
        let base = if case == "endpoint_prefix" {
            format!("{}/fixture?ignored=one&ignored=two", server.uri())
        } else {
            server.uri()
        };
        let field = if case == "endpoint_prefix" {
            "prefixModel"
        } else {
            "model"
        };
        let wire_case = &wire_cases[case];
        let provider_id = wire_case["provider"].as_str().unwrap_or_else(|| {
            if family == "responses" && wire_case.is_object() {
                "fixture-proxy"
            } else {
                provider_id
            }
        });
        let hooks = Arc::new(Mutex::new(Vec::new()));
        let resolver_hooks = (wire_case.get("headerHooks").is_some()
            || wire_case["openCodeChat"] == true)
            .then(|| Arc::clone(&hooks));
        let (models, record, native) = route(
            wire,
            provider_id,
            wire_case["modelId"]
                .as_str()
                .unwrap_or_else(|| model_fixture[field].as_str().unwrap()),
            &base,
            case,
            wire_case,
            resolver_hooks,
        );
        mount(&server, fixture, family, case).await;
        let delta_seen = Arc::new(Notify::new());
        let request = request(&record, case, wire_case, &hooks, delta_seen.clone());
        let call = observe_rust(
            &models,
            &record,
            native.clone(),
            (case, wire_case),
            request.clone(),
            &hooks,
            &delta_seen,
        )
        .await;
        let requests = captured(&server, case, wire_case).await;
        let initial_sends = requests.len();
        let mut rust = json!({"call": call, "requests": requests});
        if let Some(repeat) = wire_case.get("repeat") {
            // Use the same registry, resolver, and callback definitions on both calls.
            let call = observe_rust(
                &models,
                &record,
                native,
                (case, repeat),
                request,
                &hooks,
                &delta_seen,
            )
            .await;
            let requests: Vec<_> = captured(&server, case, wire_case)
                .await
                .into_iter()
                .skip(initial_sends)
                .collect();
            rust["repeat"] = json!({"call": call, "requests": requests});
        }
        if snapshot.is_some() {
            server.reset().await;
            mount(&server, fixture, family, case).await;
        }
        observations.push((case, server, rust));
    }
    let upstream = if let Some(snapshot) = snapshot {
        let inputs: Vec<_> = observations
            .iter()
            .map(|(case, server, _)| (case, server.uri()))
            .collect();
        Some(observe_pi(snapshot.clone(), family, json!(inputs)).await)
    } else {
        None
    };
    for (case, server, rust) in observations {
        let pi = if let Some(upstream) = &upstream {
            let mut requests = captured(&server, case, &wire_cases[case]).await;
            let mut call = upstream[case].clone();
            let repeat = call.as_object_mut().unwrap().remove("repeat");
            let remaining = repeat
                .as_ref()
                .map(|_| requests.split_off(requests.len().min(1)));
            let mut pi = json!({"call": call, "requests": requests});
            if let Some(call) = repeat {
                pi["repeat"] = json!({"call": call, "requests": remaining});
            }
            Some(pi)
        } else {
            None
        };
        println!(
            "PROVIDER_WIRE {}",
            json!({
            "provider": family, "case": case, "rust": rust, "pi": pi,
            })
        );
        let expected = &wire_cases[case];
        if expected["openCodeChat"] == true {
            regressions.extend(opencode::check(family, case, expected, &rust));
            continue;
        }
        if expected["headerError"] == true {
            regressions.extend(check_header_admission_failure(case, expected, &rust));
        } else if expected.get("headerHooks").is_some() {
            regressions.extend(check_header_options(case, expected, &rust));
            if let Some(repeat) = expected.get("repeat") {
                regressions.extend(check_header_options(case, repeat, &rust["repeat"]));
                if let Some(request) = rust["repeat"]["requests"].get(0) {
                    regressions.extend(check_custom_responses(case, repeat, request));
                }
            }
        } else {
            regressions.extend(check_rust(family, case, &rust));
        }
        if let Some(expected) = wire_cases.get(case)
            && expected["headerError"] != true
            && rust["requests"][0].is_object()
        {
            let request = &rust["requests"][0];
            if family == "azure" {
                regressions.extend(check_azure_responses(case, expected, request));
            } else {
                regressions.extend(check_custom_responses(case, expected, request));
            }
        }
    }
}

#[derive(Clone)]
enum NativeFixture {
    Anthropic(NativeOptions<AnthropicMessagesOptions>),
    Chat(NativeOptions<OpenAiCompletionsOptions>),
    Gemini(NativeOptions<GoogleGenerativeAiOptions>),
    Responses(NativeOptions<OpenAiResponsesOptions>),
}

impl NativeFixture {
    fn stream(
        self,
        models: &Models,
        record: &ChatModelRecord,
        request: Request,
        entry: &Value,
    ) -> opi_ai::models::ChatCall {
        fn start<O: Send + 'static>(
            models: &Models,
            record: &ChatModelRecord,
            request: Request,
            options: NativeOptions<O>,
            entry: &Value,
        ) -> opi_ai::models::ChatCall {
            if matches!(entry.as_str(), Some("resolved" | "typed")) {
                models.stream(record.clone(), request, options)
            } else {
                models.stream_direct(
                    record.clone(),
                    request,
                    options,
                    fixture_auth(record.wire_api()),
                )
            }
        }

        match self {
            Self::Anthropic(options) => start(models, record, request, options, entry),
            Self::Chat(options) => start(models, record, request, options, entry),
            Self::Gemini(options) => start(models, record, request, options, entry),
            Self::Responses(options) => start(models, record, request, options, entry),
        }
    }
}

fn fixture_auth(wire: WireApi) -> ResolvedAuth {
    let mut auth = opi_ai::test_support::resolved_bearer_auth();
    auth.secret = TOKEN.into();
    if matches!(
        wire,
        WireApi::AnthropicMessages | WireApi::GoogleGenerativeAi
    ) {
        auth.scheme = AuthScheme::ApiKey;
    }
    auth
}

fn route(
    wire: WireApi,
    provider_id: &str,
    model_id: &str,
    base: &str,
    case: &str,
    wire_case: &Value,
    resolver_hooks: Option<Arc<Mutex<Vec<Value>>>>,
) -> (Models, ChatModelRecord, Option<NativeFixture>) {
    use opi_ai::providers::{
        anthropic::AnthropicProvider,
        azure_openai::AzureOpenAIProvider,
        collection::{BuiltinOverrides, canonical_route, register_builtin},
        gemini::GeminiProvider,
        openai::OpenAiChatProvider,
        openai_responses::{OpenAiResponsesProvider, ResponsesConfig},
        vertex::VertexProvider,
    };
    let azure_standard = azure_standard_endpoint(base, case);
    let logical_origin = fixture_origin(base, wire_case);
    let initial_origin = wire_case["modelHost"]
        .as_str()
        .map(|host| fixture_host(base, host));
    let client = Arc::new(
        if azure_standard.is_some() || logical_origin.is_some() || initial_origin.is_some() {
            HttpClientBuilder::new()
                .proxy(ProxyConfig {
                    url: Some(base.into()),
                    no_proxy: None,
                })
                .build()
                .unwrap()
        } else {
            HttpClient::new()
        },
    );
    let azure_chat = case == "azure_standard_chat_query";
    let wire = if azure_chat {
        WireApi::OpenAiCompletions
    } else {
        wire
    };
    let mut model = ModelInfo::new(
        model_id,
        model_id,
        wire,
        ModelCapabilities::new(200_000, 8192).with_streaming(true),
    );
    let compat: serde_json::Map<_, _> = ["promptCacheKeyMode", "sessionAffinityFormat"]
        .into_iter()
        .filter_map(|key| {
            wire_case
                .get(key)
                .map(|value| (key.to_owned(), value.clone()))
        })
        .collect();
    if !compat.is_empty() {
        use opi_ai::catalog::{CatalogRecord, decode_document};
        let document = json!({"providers": {(provider_id): {"models": [{
            "id": model_id, "name": model_id, "type": "chat", "api": wire.as_str(),
            "contextWindow": 200_000, "maxTokens": 8192, "input": ["text"],
            "compat": compat,
        }]}}});
        let mut catalog = decode_document(&document).unwrap();
        let CatalogRecord::Chat(record) = catalog.remove(provider_id).unwrap().models.remove(0)
        else {
            panic!("expected a Responses chat record");
        };
        model = *record;
    }
    if let Some(headers) = wire_case["modelHeaders"].as_object() {
        model.headers = headers
            .iter()
            .map(|(name, value)| (name.clone(), value.as_str().map(str::to_owned)))
            .collect();
    }
    if wire == WireApi::AnthropicMessages {
        model = model
            .with_compat(WireCompat::AnthropicMessages(AnthropicMessagesCompat {
                supports_strict_tools: true,
                ..Default::default()
            }))
            .unwrap();
    }
    if !azure_chat && matches!(wire, WireApi::OpenAiCompletions | WireApi::OpenAiResponses) {
        let prefix = if wire == WireApi::OpenAiResponses && wire_case.is_object() {
            "/fixture-responses/v1"
        } else {
            "/v1"
        };
        let prefix = if wire_case["resolverBase"] == true {
            "/unresolved/v1"
        } else {
            prefix
        };
        let origin = initial_origin
            .as_deref()
            .or(logical_origin.as_deref())
            .unwrap_or(base);
        model = model.with_base_url(format!("{origin}{prefix}"));
    }
    if wire == WireApi::OpenAiCompletions {
        model = model
            .with_compat(WireCompat::OpenAiCompletions(CompatConfig {
                max_tokens_field: Some("max_tokens".into()),
                store: (wire_case["openCodeChat"] == true)
                    .then_some(opi_ai::types::model::ChatStoreField::Omit),
                ..Default::default()
            }))
            .unwrap();
    }
    if wire_case["openCodeChat"] == true && wire != WireApi::OpenAiCompletions {
        let origin = initial_origin
            .as_deref()
            .or(logical_origin.as_deref())
            .unwrap_or(base);
        let version = if wire == WireApi::GoogleGenerativeAi {
            "/v1beta"
        } else {
            ""
        };
        model = model.with_base_url(format!("{origin}{version}"));
    }
    if azure_chat {
        let endpoint = azure_standard.expect("standard Azure Chat fixture");
        let mut models = Models::new();
        let context = OwnedRecordingContext::new(&[
            ("AZURE_OPENAI_API_KEY", TOKEN),
            ("AZURE_OPENAI_BASE_URL", &endpoint),
        ]);
        models.set_auth_context(context.clone());
        register_builtin(&mut models, context, client, &BuiltinOverrides::default()).unwrap();
        return (models, ChatModelRecord::new(provider_id, model), None);
    }
    if wire_case["opencodeBuiltin"] == true {
        let mut models = Models::new();
        let mut overrides = BuiltinOverrides::default();
        overrides
            .base_urls
            .insert(provider_id.into(), model.base_url.clone().unwrap());
        let context = Arc::new(OpenCodeFixtureAuth(resolver_hooks.unwrap()));
        register_builtin(&mut models, context, client, &overrides).unwrap();
        return (models, ChatModelRecord::new(provider_id, model), None);
    }
    let route_headers = fixture_headers(&wire_case["routeHeaders"]);
    let resolver: Arc<dyn AuthResolver> = if let Some(hooks) = resolver_hooks {
        Arc::new(WireAuthResolver {
            hooks,
            endpoint: if initial_origin.is_some() {
                Some(format!(
                    "{}/v1beta",
                    logical_origin.as_deref().unwrap_or(base)
                ))
            } else {
                (wire_case["resolverBase"] == true).then(|| format!("{base}/fixture-responses/v1"))
            },
            selected_endpoint: model.base_url.clone(),
            scheme: fixture_auth(wire).scheme,
            headers: std::iter::once(wire_case)
                .chain(wire_case.get("repeat"))
                .map(|case| fixture_header_options(&case["resolverHeaders"]))
                .collect(),
            calls: AtomicUsize::new(0),
        })
    } else {
        let scheme = match wire {
            WireApi::BedrockConverseStream => bedrock::auth(),
            WireApi::OpenAiCompletions | WireApi::OpenAiResponses => AuthScheme::Bearer,
            _ => AuthScheme::ApiKey,
        };
        Arc::new(StaticAuthResolver::new(scheme, TOKEN.into()))
    };
    if wire_case["openCodeChat"] == true {
        let mut models = Models::new();
        let model_base = model.base_url.clone();
        let native = match wire {
            WireApi::AnthropicMessages => {
                let provider = AnthropicProvider::for_route(
                    provider_id.into(),
                    vec![model.clone()],
                    model_base,
                    Default::default(),
                    client,
                    false,
                );
                let api = AnthropicMessagesChatApi::new(Arc::new(provider), model.clone()).unwrap();
                let handle = models
                    .register_chat_api(Arc::new(api), resolver, AuthProvenanceSource::Static)
                    .unwrap();
                NativeFixture::Anthropic(handle.options(Default::default()))
            }
            WireApi::OpenAiCompletions => {
                let provider = OpenAiChatProvider::for_route(
                    model_base,
                    provider_id.into(),
                    Default::default(),
                    vec![model.clone()],
                    client,
                );
                let api = OpenAiCompletionsChatApi::new(Arc::new(provider), model.clone()).unwrap();
                let handle = models
                    .register_chat_api(Arc::new(api), resolver, AuthProvenanceSource::Static)
                    .unwrap();
                NativeFixture::Chat(handle.options(Default::default()))
            }
            WireApi::GoogleGenerativeAi => {
                let provider =
                    GeminiProvider::with_client(None, client).with_models(vec![model.clone()]);
                let api =
                    GoogleGenerativeAiChatApi::new(Arc::new(provider), model.clone()).unwrap();
                let handle = models
                    .register_chat_api(Arc::new(api), resolver, AuthProvenanceSource::Static)
                    .unwrap();
                NativeFixture::Gemini(handle.options(Default::default()))
            }
            _ => unreachable!("OpenCode chat option fixture wire"),
        };
        return (
            models,
            ChatModelRecord::new(provider_id, model),
            Some(native),
        );
    }
    let provider: Box<dyn Provider> = match wire {
        WireApi::AnthropicMessages => Box::new(AnthropicProvider::for_route(
            provider_id.into(),
            vec![model.clone()],
            Some(base.into()),
            Default::default(),
            client,
            false,
        )),
        WireApi::OpenAiCompletions => Box::new(OpenAiChatProvider::for_route(
            Some(format!("{base}/v1")),
            provider_id.into(),
            Default::default(),
            vec![model.clone()],
            client,
        )),
        WireApi::OpenAiResponses => {
            let provider_id = wire_case["innerProvider"].as_str().unwrap_or(provider_id);
            let base_url = Some(format!("{base}/v1"));
            if matches!(wire_case["entry"].as_str(), Some("direct" | "resolved")) {
                let mut registered = model.clone();
                registered.headers.clear();
                let provider = OpenAiResponsesProvider::for_route(
                    base_url,
                    provider_id.into(),
                    opi_ai::ProviderHeaders::try_for_openai_responses(route_headers).unwrap(),
                    vec![registered.clone()],
                    client,
                );
                let api = OpenAiResponsesChatApi::new(Arc::new(provider), registered).unwrap();
                let mut models = Models::new();
                let handle = models
                    .register_chat_api(Arc::new(api), resolver, AuthProvenanceSource::Static)
                    .unwrap();
                return (
                    models,
                    ChatModelRecord::new(provider_id, model),
                    Some(NativeFixture::Responses(
                        handle.options(OpenAiResponsesOptions::default()),
                    )),
                );
            }
            if route_headers.is_empty() {
                Box::new(OpenAiResponsesProvider::for_route(
                    base_url,
                    provider_id.into(),
                    Default::default(),
                    vec![model.clone()],
                    client,
                ))
            } else {
                let mut provider = OpenAiResponsesProvider::with_auth_extra(
                    base_url,
                    ResponsesConfig::default(),
                    provider_id.into(),
                    route_headers,
                    client,
                );
                provider.replace_model_catalog(vec![model.clone()]).unwrap();
                Box::new(provider)
            }
        }
        WireApi::AzureOpenAiResponses => Box::new(
            AzureOpenAIProvider::for_records(
                Some(azure_standard.unwrap_or_else(|| {
                    let path = wire_case["basePath"]
                        .as_str()
                        .unwrap_or("/openai/v1?fixture=proxy&api-version=stale");
                    format!("{base}{path}")
                })),
                vec![model.clone()],
                Some("v1".into()),
            )
            .unwrap()
            .with_client(client),
        ),
        WireApi::GoogleGenerativeAi => Box::new(
            GeminiProvider::with_client(Some(base.into()), client).with_models(vec![model.clone()]),
        ),
        WireApi::GoogleVertex => Box::new(
            VertexProvider::express(Some(base.into()))
                .with_client(client)
                .with_models(vec![model.clone()]),
        ),
        WireApi::BedrockConverseStream => bedrock::provider(base, client, model.clone()),
        _ => unreachable!("fixture uses one of the pinned SDK wires"),
    };
    let provider = if wire_case.get("innerProvider").is_some() {
        canonical_route(provider_id, vec![model.clone()], provider)
    } else {
        provider
    };
    let mut models = Models::new();
    models
        .register_route(
            provider,
            resolver,
            AuthProvenanceSource::Static,
            Default::default(),
        )
        .unwrap();
    (models, ChatModelRecord::new(provider_id, model), None)
}

struct WireAuthResolver {
    hooks: Arc<Mutex<Vec<Value>>>,
    endpoint: Option<String>,
    selected_endpoint: Option<String>,
    scheme: AuthScheme,
    headers: Vec<Vec<(String, Option<String>)>>,
    calls: AtomicUsize,
}

impl AuthResolver for WireAuthResolver {
    fn resolve(&self) -> BoxAuthFuture<'_, Result<ResolvedAuth, ProviderError>> {
        Box::pin(async {
            self.hooks.lock().unwrap().push(json!(["resolver"]));
            let mut auth = opi_ai::test_support::resolved_bearer_auth();
            auth.secret = RESOLVED_TOKEN.into();
            auth.scheme = self.scheme.clone();
            auth.base_url = self.endpoint.clone();
            Ok(auth)
        })
    }

    fn resolve_scoped_chat<'a>(
        &'a self,
        model: Option<&'a ModelInfo>,
        _env: &'a AuthEnv,
    ) -> BoxAuthFuture<'a, Result<ResolvedChatAuth, ProviderError>> {
        Box::pin(async move {
            let model_base_url = model.and_then(|model| model.base_url.as_deref());
            let auth = self.resolve_for_endpoint(model_base_url).await?;
            if model.is_none_or(|model| model.wire_api != WireApi::OpenAiResponses) {
                return Ok(ResolvedChatAuth::new(auth, Vec::new()));
            }
            assert_eq!(model_base_url, self.selected_endpoint.as_deref());
            let index = self.calls.fetch_add(1, Ordering::SeqCst);
            let headers = self
                .headers
                .get(index)
                .expect("one resolution per logical call");
            let output = ResolvedChatAuth::new(auth, headers.clone());
            let debug = format!("{output:?}");
            assert!(!debug.contains(RESOLVED_TOKEN) && !debug.contains("private-fixture-resolver"));
            Ok(output)
        })
    }
}

struct OpenCodeFixtureAuth(Arc<Mutex<Vec<Value>>>);

impl AuthContext for OpenCodeFixtureAuth {
    fn env(&self, name: &str) -> Result<Option<String>, AuthContextError> {
        if name == "OPENCODE_API_KEY" {
            self.0.lock().unwrap().push(json!(["resolver"]));
            return Ok(Some(RESOLVED_TOKEN.into()));
        }
        Ok(None)
    }

    fn file_exists(&self, _path: &str) -> Result<bool, AuthContextError> {
        Ok(false)
    }
}

fn fixture_headers(value: &Value) -> Vec<(String, String)> {
    value
        .as_object()
        .into_iter()
        .flatten()
        .map(|(name, value)| (name.clone(), value.as_str().unwrap().to_owned()))
        .collect()
}

fn fixture_header_options(value: &Value) -> Vec<(String, Option<String>)> {
    value
        .as_object()
        .into_iter()
        .flatten()
        .map(|(name, value)| (name.clone(), value.as_str().map(str::to_owned)))
        .collect()
}

fn request(
    record: &ChatModelRecord,
    case: &str,
    wire_case: &Value,
    hooks: &Arc<Mutex<Vec<Value>>>,
    delta_seen: Arc<Notify>,
) -> Request {
    let mut request = base_request(&format!("{}:{}", record.provider_id(), record.model_id()));
    let schema = json!({
        "type": "object", "properties": {"value": {"type": "string"}, "optional": {"type": "number"}},
        "required": ["value"],
    });
    let tools = if case == "strict" {
        [
            ("preferred", StrictPreference::Prefer),
            ("required", StrictPreference::Require),
        ]
        .into_iter()
        .map(|(name, strict)| ToolDef {
            name: name.into(),
            description: "Look up a value".into(),
            input_schema: schema.clone(),
            constrained_sampling: Some(ConstrainedSampling::JsonSchema { strict }),
        })
        .collect()
    } else {
        Vec::new()
    };
    request.context = normalize_context(Context {
        system_prompt: Some("provider system".into()),
        messages: vec![Message::User(UserMessage {
            content: vec![InputContent::Text {
                text: "say hello".into(),
            }],
            timestamp_ms: 1,
        })],
        tools,
    })
    .unwrap();
    request.max_tokens = Some(128);
    request.temperature = Some(0.25);
    request.cache_retention = match wire_case["cacheRetention"].as_str() {
        Some("long") => CacheRetention::Long,
        None if wire_case.is_object() && wire_case["openCodeChat"] != true => CacheRetention::None,
        _ => CacheRetention::Disabled,
    };
    request.session_id = wire_case["sessionId"].as_str().map(str::to_owned);
    if wire_case["openCodeChat"] != true && wire_case.get("headerHooks").is_none() {
        request.extra_headers = fixture_headers(&wire_case["callHeaders"]);
    }
    if let Some(key) = wire_case.get("samplingPromptCacheKey") {
        request.sampling_params = Some(serde_json::Map::from_iter([(
            "prompt_cache_key".into(),
            key.clone(),
        )]));
    }
    request.timeout = Some(Duration::from_secs(5));
    let payload = Arc::clone(hooks);
    let response = Arc::clone(hooks);
    let raw = Arc::clone(hooks);
    let abort = case.starts_with("abort").then(|| request.cancel.clone());
    request.callbacks = RequestCallbacks::new()
        .with_async_on_payload(move |body| {
            let payload = Arc::clone(&payload);
            async move {
                payload.lock().unwrap().push(json!(["payload"]));
                Ok(Some(body))
            }
        })
        .with_async_on_response(move |status, headers| {
            let response = Arc::clone(&response);
            async move {
                let mark = headers
                    .iter()
                    .find(|(k, _)| k == "x-wire-fixture")
                    .map(|(_, v)| v);
                response
                    .lock()
                    .unwrap()
                    .push(json!(["response", status, mark]));
                Ok(())
            }
        })
        .with_async_on_raw(move |event| {
            let raw = Arc::clone(&raw);
            let abort = abort.clone();
            let delta_seen = delta_seen.clone();
            async move {
                let name = event["type"].as_str().unwrap_or("chunk");
                raw.lock().unwrap().push(json!(["raw", name]));
                if let Some(cancel) = abort
                    && (event["fixtureAbort"] == true || event["responseId"] == "abort_fixture")
                {
                    tokio::time::timeout(Duration::from_secs(3), delta_seen.notified())
                        .await
                        .map_err(|_| {
                            opi_ai::CallbackError::new(
                                "fixture did not receive its first text delta",
                            )
                        })?;
                    cancel.cancel();
                }
                Ok(())
            }
        });
    if wire_case.get("headerHooks").is_some() {
        request.callbacks = request
            .callbacks
            .with_openai_responses_headers(fixture_header_options(&wire_case["callHeaders"]));
    }
    if wire_case["openCodeChat"] == true {
        request.callbacks = request
            .callbacks
            .with_chat_headers(fixture_header_options(&wire_case["callHeaders"]));
    }
    if wire_case["transformHeaders"].is_object()
        || wire_case["transformInput"] == true
        || wire_case["transformError"] == true
    {
        let hooks = Arc::clone(hooks);
        let output = fixture_header_options(&wire_case["transformHeaders"]);
        let fail = wire_case["transformError"] == true;
        let forward_input = wire_case["transformInput"] == true;
        let transform = move |input: Vec<(String, Option<String>)>| {
            let hooks = Arc::clone(&hooks);
            let output = output.clone();
            async move {
                hooks.lock().unwrap().push(json!([
                    "headers",
                    serde_json::Map::from_iter(
                        input
                            .iter()
                            .map(|(name, value)| (name.clone(), json!(value)))
                    )
                ]));
                tokio::task::yield_now().await;
                if fail {
                    return Err(opi_ai::CallbackError::new(
                        "Authorization: Bearer private-fixture-hook",
                    ));
                }
                hooks.lock().unwrap().push(json!(["headers_return"]));
                Ok(if forward_input { input } else { output })
            }
        };
        request.callbacks = if wire_case["openCodeChat"] == true {
            request.callbacks.with_chat_header_transform(transform)
        } else {
            request
                .callbacks
                .with_openai_responses_header_transform(transform)
        };
    }
    request
}

async fn observe_rust(
    models: &Models,
    record: &ChatModelRecord,
    native: Option<NativeFixture>,
    (case, wire_case): (&str, &Value),
    request: Request,
    hooks: &Arc<Mutex<Vec<Value>>>,
    delta_seen: &Notify,
) -> Value {
    let mut events = Vec::new();
    let result = if record.wire_api() != WireApi::BedrockConverseStream
        && matches!(case, "retry" | "retry_veto" | "retry_delay_cap")
    {
        let prepared = models
            .prepare_call_with_policy(
                &request.model.clone(),
                request,
                AcquisitionPolicy {
                    max_retry_delay_ms: if case == "retry_delay_cap" {
                        50
                    } else {
                        60_000
                    },
                    ..AcquisitionPolicy::with_max_retries(1)
                },
            )
            .await
            .unwrap();
        loop {
            let mut stream = ChatStream::new(prepared.start_attempt().unwrap());
            let mut attempt = Vec::new();
            drain(&mut stream, &mut attempt, delta_seen).await;
            let result = stream.result().await;
            match prepared.retry_admission() {
                Some(retry) if result.is_err() => {
                    assert_eq!(attempt, [json!(["error"])]);
                    tokio::time::sleep(Duration::from_millis(retry.delay_ms)).await;
                }
                _ => {
                    events = attempt;
                    break result;
                }
            }
        }
    } else if wire_case["entry"] == "prepared" {
        let prepared = models
            .prepare_call(&request.model.clone(), request)
            .await
            .unwrap();
        let mut stream = ChatStream::new(prepared.start_attempt().unwrap());
        drain(&mut stream, &mut events, delta_seen).await;
        stream.result().await
    } else if matches!(
        wire_case["entry"].as_str(),
        Some("factory" | "factory-simple")
    ) {
        let provider = models
            .registry()
            .get_provider(record.provider_id())
            .unwrap();
        let auth = fixture_auth(record.wire_api());
        let stream = if wire_case["entry"] == "factory-simple" {
            provider.stream_model_resource_attempt(
                record.info().clone(),
                Default::default(),
                request,
                auth,
                AttemptContext {
                    invocation_id: "fixture-invocation".into(),
                    attempt: 1,
                    max_attempts: 1,
                    payload_variant: PayloadVariant::Ordinary,
                },
                None,
            )
        } else {
            provider.stream_prepared(request, auth)
        };
        let mut stream = ChatStream::new(stream);
        drain(&mut stream, &mut events, delta_seen).await;
        stream.result().await
    } else {
        let mut call = match native {
            Some(native) => native.stream(models, record, request, &wire_case["entry"]),
            None => models.stream_simple(record.clone(), request, Default::default()),
        };
        drain(&mut call, &mut events, delta_seen).await;
        call.result_after_cleanup().await
    };
    let (message, error) = match &result {
        Ok(message) => (message, None),
        Err(failure) => (failure.message(), Some(failure.cause().to_string())),
    };
    let thinking: Vec<_> = message
        .content
        .iter()
        .filter_map(|block| match block {
            opi_ai::message::AssistantContent::Thinking { thinking, .. } => Some(thinking.as_str()),
            _ => None,
        })
        .collect();
    let mut trace = json!({
        "hooks": std::mem::take(&mut *hooks.lock().unwrap()),
        "events": events,
        "result": {
            "stop": message.stop_reason, "raw_stop": message.raw_stop_reason,
            "text": message_text(message), "id": message.response_id,
            "thinking": thinking,
            "diagnostics": message.diagnostics,
            "usage": [message.usage.input_tokens, message.usage.output_tokens, message.usage.total_tokens],
            "bucket_total": message.usage.bucket_total_tokens(),
            "error": error,
        },
    });
    if wire_case["headerError"] == true
        && let Err(failure) = &result
    {
        trace["result"]["request_rejected"] = json!(
            matches!(
                failure.cause(),
                opi_ai::provider::ProviderError::RequestFailed(_)
            ) && !failure.cause().is_retryable()
        );
    }
    if wire_case["transformError"] == true || wire_case["protectedTransform"] == true {
        trace["result"]["callback_rejected"] = json!(result.as_ref().is_err_and(|failure| {
            matches!(failure.cause(), ProviderError::CallbackPhase(_))
                && !failure.cause().is_retryable()
        }));
    }
    if wire_case.get("protectedResolver").is_some() {
        trace["result"]["resolver_rejected"] = json!(result.as_ref().is_err_and(|failure| {
            matches!(failure.cause(), ProviderError::RequestFailed(_))
                && !failure.cause().is_retryable()
        }));
    }
    trace
}

async fn drain(
    stream: &mut (impl futures_util::Stream<Item = Result<AssistantStreamEvent, CallFailure>> + Unpin),
    rows: &mut Vec<Value>,
    delta_seen: &Notify,
) {
    while let Some(item) = stream.next().await {
        match item {
            Ok(AssistantStreamEvent::TextDelta {
                content_index,
                delta,
                ..
            }) => {
                rows.push(json!(["text_delta", content_index, delta]));
                delta_seen.notify_one();
            }
            Ok(AssistantStreamEvent::ToolCallDelta {
                content_index,
                delta,
                ..
            }) => {
                rows.push(json!(["tool_call_delta", content_index, delta]));
            }
            Ok(event) => {
                let event = serde_json::to_value(event).unwrap();
                rows.push(json!([event["type"]]));
            }
            Err(_) => rows.push(json!(["error"])),
        }
    }
}

async fn mount(server: &MockServer, fixture: &Value, family: &str, case: &str) {
    if family == "bedrock" {
        bedrock::mount(server, case).await;
        return;
    }
    let family = if case == "azure_standard_chat_query" {
        "chat"
    } else {
        family
    };
    let reply = fixture_stream(fixture, family, case);
    let fail = match case {
        "forbidden" => Some((403_u16, "permission_error", "controlled request denied")),
        "retry" | "retry_veto" | "retry_delay_cap" => {
            Some((503, "overloaded_error", "controlled temporary failure"))
        }
        "strict" => Some((
            400,
            "invalid_request_error",
            "The compiled grammar is too large",
        )),
        _ => None,
    };
    let google = matches!(family, "gemini" | "vertex");
    let forbidden = case == "forbidden";
    let veto = case == "retry_veto";
    let retry_after = if case == "retry_delay_cap" {
        "50.5"
    } else {
        "1"
    };
    let hits = std::sync::atomic::AtomicUsize::new(0);
    Mock::given(method("POST")).respond_with(move |_: &wiremock::Request| {
        use std::sync::atomic::Ordering::SeqCst;
        let index = hits.fetch_add(1, SeqCst);
        if let Some((status, kind, message)) = fail.filter(|_| index == 0 || forbidden) {
            let details = if google {
                json!({"code": status, "message": message, "status": if status == 403 {"PERMISSION_DENIED"} else {"UNAVAILABLE"}})
            } else {
                json!({"type": kind, "message": message})
            };
            let rejection = ResponseTemplate::new(status)
                .set_body_json(json!({"type": "error", "error": details}))
                .insert_header("retry-after-ms", retry_after)
                .insert_header("x-wire-fixture", "rejected");
            return if veto { rejection.insert_header("x-should-retry", "false") } else { rejection };
        }
        reply.clone()
    }).mount(server).await;
}

fn fixture_stream(fixture: &Value, family: &str, case: &str) -> ResponseTemplate {
    ResponseTemplate::new(200)
        .set_body_raw(
            fixture_stream_body(fixture, family, case),
            "text/event-stream",
        )
        .insert_header("x-wire-fixture", "accepted")
}

fn fixture_stream_body(fixture: &Value, family: &str, case: &str) -> String {
    let protocol = &fixture["streams"][fixture["providers"][family]["stream"].as_str().unwrap()];
    let mut body = String::new();
    let prefix = if matches!(case, "blocked" | "native_tool") {
        "empty"
    } else {
        "prefix"
    };
    for item in protocol[prefix].as_array().unwrap().iter().chain(
        protocol[match case {
            "cut" => "empty",
            "abort" => "abort",
            "abort_nonempty" => "abort_nonempty",
            "stream_error" => "error",
            "blocked" | "continuation" | "native_tool" => case,
            _ => "terminal",
        }]
        .as_array()
        .unwrap(),
    ) {
        if let Some(event) = item.get("event").and_then(Value::as_str) {
            body.push_str(&format!("event: {event}\n"));
        }
        let data = &item["data"];
        let text = data
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| data.to_string());
        body.push_str(&format!("data: {text}\n\n"));
    }
    body
}

fn azure_standard_endpoint(peer: &str, case: &str) -> Option<String> {
    let path_and_query = match case {
        "azure_standard_query" => "/openai/v1?fixture=one&fixture=two&api-version=stale",
        "azure_rewritten_query" => "/openai/v1/responses?fixture=one&fixture=two&api-version=stale",
        "azure_standard_chat_query" => "/openai/v1?fixture=one&fixture=two",
        _ => return None,
    };
    let peer = url::Url::parse(peer).unwrap();
    Some(format!(
        "http://fixture.openai.azure.com:{}{path_and_query}",
        peer.port().unwrap()
    ))
}

fn fixture_origin(peer: &str, spec: &Value) -> Option<String> {
    let hostname = spec["logicalHost"].as_str()?;
    Some(fixture_host(peer, hostname))
}

fn fixture_host(peer: &str, hostname: &str) -> String {
    let port = url::Url::parse(peer).unwrap().port().unwrap();
    format!("http://{hostname}:{port}")
}

async fn captured(server: &MockServer, case: &str, wire_case: &Value) -> Vec<Value> {
    let authority = server.address().to_string();
    let expected_host = azure_standard_endpoint(&server.uri(), case)
        .or_else(|| fixture_origin(&server.uri(), wire_case))
        .map(|origin| url::Url::parse(&origin).unwrap().authority().to_owned())
        .unwrap_or(authority);
    server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .map(|req| {
            let headers: Vec<_> = [
                "authorization",
                "api-key",
                "x-api-key",
                "x-goog-api-key",
                "anthropic-version",
                "x-amz-security-token",
            ]
            .into_iter()
            .filter_map(|name| {
                req.headers
                    .get(name)
                    .map(|value| (name, bedrock::stable_authorization(value.to_str().unwrap())))
            })
            .collect();
            let mut request = json!({
                "method": req.method.as_str(), "path": req.url.path(),
                "query": req.url.query(), "auth": headers,
                "host_matches_peer": req.headers.get("host").and_then(|value| value.to_str().ok()) == Some(expected_host.as_str()),
                "body": req.body_json::<Value>().unwrap(),
            });
            if wire_case.is_object() {
                let affinity_headers: serde_json::Map<_, _> = ["session-id", "session_id", "x-client-request-id", "x-session-id", "x-session-affinity"]
                    .into_iter()
                    .filter_map(|name| {
                        wire_header(&req.headers, name).map(|value| (name.to_owned(), value))
                    })
                    .collect();
                request["affinity_headers"] = json!(affinity_headers);
            }
            if wire_case.get("observeHeaders").is_some() {
                let values: serde_json::Map<_, _> = req.headers.keys()
                    .filter(|name| name.as_str().starts_with("x-fixture-"))
                    .map(|name| (name.as_str().to_owned(), wire_header(&req.headers, name.as_str()).unwrap()))
                    .collect();
                request["options_headers"] = json!(values);
            }
            if wire_case.get("opencodeSessionHeader").is_some() {
                request["opencode_session"] =
                    wire_header(&req.headers, "x-opencode-session").unwrap_or(Value::Null);
            }
            request
        })
        .collect()
}

fn wire_header(headers: &reqwest::header::HeaderMap, name: &str) -> Option<Value> {
    // Each field octet becomes its Latin-1 code point. Keep duplicate values
    // visible so the fixture can require exactly one value for a header.
    let mut values = headers.get_all(name).iter().map(|value| {
        value
            .as_bytes()
            .iter()
            .copied()
            .map(char::from)
            .collect::<String>()
    });
    let first = values.next()?;
    let mut remaining = values.peekable();
    if remaining.peek().is_none() {
        Some(json!(first))
    } else {
        Some(json!(
            std::iter::once(first).chain(remaining).collect::<Vec<_>>()
        ))
    }
}

async fn observe_pi(snapshot: PathBuf, family: &str, inputs: Value) -> Value {
    let args = [family.to_owned(), inputs.to_string()];
    upstream_observer(snapshot, "observe_provider_wire.mjs", args).await
}

async fn upstream_observer<const N: usize>(
    snapshot: PathBuf,
    script: &str,
    args: [String; N],
) -> Value {
    let observer = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../scripts/pi-sdk-conformance/differential/tools/providers")
        .join(script);
    let output = tokio::task::spawn_blocking(move || {
        std::process::Command::new("node")
            .arg(observer)
            .arg(snapshot)
            .args(args)
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn check_rust(family: &str, case: &str, run: &Value) -> Vec<String> {
    if family == "bedrock" {
        return bedrock::check(case, run);
    }
    let call = &run["call"];
    let google = matches!(family, "gemini" | "vertex");
    let rejected_retry = !google && matches!(case, "retry_veto" | "retry_delay_cap");
    let retry = matches!(case, "retry" | "retry_veto" | "retry_delay_cap") && !rejected_retry;
    let attempt_count = if retry || case == "strict" { 2 } else { 1 };
    let statuses: Vec<_> = call["hooks"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row[0] == "response")
        .map(|row| row[1].as_u64().unwrap())
        .collect();
    let expected_statuses = match case {
        "forbidden" => vec![403],
        _ if rejected_retry || (retry && google) => vec![503],
        "retry" => vec![503, 200],
        "strict" => vec![400, 200],
        _ if google => vec![],
        _ => vec![200],
    };
    let expected_stop = match case {
        _ if rejected_retry => "error",
        "forbidden" | "cut" | "stream_error" | "blocked" => "error",
        "abort" | "abort_nonempty" => "aborted",
        "continuation" => "length",
        "native_tool" => "tool_use",
        _ => "stop",
    };
    let mut failures = Vec::new();
    if run["requests"].as_array().unwrap().len() != attempt_count {
        failures.push(format!(
            "{case}: expected {attempt_count} sends, saw {}",
            run["requests"]
        ));
    }
    if statuses != expected_statuses {
        failures.push(format!(
            "{case}: expected response statuses {expected_statuses:?}, got {statuses:?}"
        ));
    }
    if call["result"]["stop"] != expected_stop {
        failures.push(format!(
            "{case}: expected stop {expected_stop}, saw {}",
            call["result"]
        ));
    }
    let no_text = rejected_retry || matches!(case, "forbidden" | "blocked" | "native_tool");
    let retained_text = if no_text {
        ""
    } else if case == "abort_nonempty" {
        "Hello!"
    } else {
        "Hello"
    };
    if call["result"]["text"] != retained_text {
        failures.push(format!("{case}: wrong retained text {}", call["result"]));
    }
    if case.starts_with("abort") {
        let tail = match (family, case) {
            ("chat", "abort") => Some(vec![json!(["text_end"])]),
            ("chat", _) => Some(vec![json!(["text_delta", 0, "!"]), json!(["text_end"])]),
            ("anthropic" | "responses" | "azure", "abort") => {
                Some(vec![json!(["text_delta", 0, ""])])
            }
            ("anthropic" | "responses" | "azure", _) => Some(vec![json!(["text_delta", 0, "!"])]),
            _ => None,
        };
        if let Some(mut tail) = tail {
            tail.push(json!(["error"]));
            let events = call["events"].as_array().unwrap();
            if !events.ends_with(&tail) {
                failures.push(format!("{case}: missing cancellation tail {events:?}"));
            }
        }
    }
    let resource_request = match case {
        "azure_standard_query" => Some((
            "/openai/v1/responses",
            "api-version=v1&fixture=one&fixture=two",
        )),
        "azure_rewritten_query" => Some(("/openai/v1/responses", "api-version=v1")),
        "azure_standard_chat_query" => {
            Some(("/openai/v1/chat/completions", "fixture=one&fixture=two"))
        }
        _ => None,
    };
    if let Some((path, query)) = resource_request {
        let request = &run["requests"][0];
        if request["query"] != query
            || request["path"] != path
            || request["host_matches_peer"] != true
        {
            failures.push(format!("{case}: wrong Azure resource request {request}"));
        }
    }
    failures
}

fn check_azure_responses(case: &str, expected: &Value, request: &Value) -> Vec<String> {
    let mut failures = Vec::new();
    let path = expected["path"].as_str().unwrap_or("/openai/v1/responses");
    let query = expected["query"]
        .as_str()
        .unwrap_or("fixture=proxy&api-version=v1");
    if request["path"] != path || request["query"] != query || request["host_matches_peer"] != true
    {
        failures.push(format!("{case}: wrong Azure Responses target {request}"));
    }
    let body = &request["body"];
    if body.get("prompt_cache_key") != expected.get("promptCacheKey")
        || body.get("prompt_cache_options").is_some()
        || body.get("prompt_cache_retention").is_some()
        || request["affinity_headers"] != json!({})
    {
        failures.push(format!("{case}: wrong Azure Responses affinity {request}"));
    }
    failures
}

fn check_custom_responses(case: &str, expected: &Value, request: &Value) -> Vec<String> {
    let mut failures = Vec::new();
    let path = if expected["resolverBase"] == true {
        "/unresolved/v1/responses"
    } else {
        "/fixture-responses/v1/responses"
    };
    if request["path"] != path
        || !request["query"].is_null()
        || request["host_matches_peer"] != true
    {
        failures.push(format!("{case}: wrong custom Responses target {request}"));
    }
    let cache_fields: serde_json::Map<_, _> = request["body"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(key, _)| key.starts_with("prompt_cache_"))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    if json!(cache_fields) != expected["cacheFields"]
        || request["affinity_headers"] != expected["affinityHeaders"]
    {
        failures.push(format!("{case}: wrong custom Responses affinity {request}"));
    }
    if let Some(header) = expected.get("opencodeSessionHeader")
        && request.get("opencode_session") != Some(header)
    {
        failures.push(format!("{case}: wrong OpenCode session header {request}"));
    }
    failures
}

fn check_header_admission_failure(case: &str, spec: &Value, run: &Value) -> Vec<String> {
    let call = &run["call"];
    let result = &call["result"];
    let error = result["error"].as_str().unwrap_or_default();
    let mut hooks = spec["headerHooks"].as_array().cloned().unwrap_or_default();
    hooks.push(json!(["payload"]));
    if run["requests"] != json!([])
        || call["hooks"] != json!(hooks)
        || call["events"] != json!([["error"]])
        || result["stop"] != "error"
        || result["text"] != ""
        || result["request_rejected"] != true
        || !error.contains(
            spec["headerErrorName"]
                .as_str()
                .unwrap_or("affinity header"),
        )
        || error.contains("private-fixture")
    {
        return vec![format!(
            "{case}: expected a redacted local header error after payload, saw {run}"
        )];
    }
    Vec::new()
}

fn check_header_options(case: &str, spec: &Value, run: &Value) -> Vec<String> {
    let hooks = run["call"]["hooks"].as_array().unwrap();
    let mut expected = spec["headerHooks"].as_array().unwrap().clone();
    let mut failures = Vec::new();
    if let Some(name) = spec["protectedResolver"].as_str() {
        let result = &run["call"]["result"];
        if run["requests"] != json!([])
            || *hooks != [json!(["resolver"])]
            || run["call"]["events"] != json!([["error"]])
            || result["resolver_rejected"] != true
            || result["stop"] != "error"
            || result["text"] != ""
            || !result["id"].is_null()
            || result["error"].as_str().is_none_or(|error| {
                !error.contains(&format!("resolver header '{name}' is reserved"))
                    || error.contains("private-fixture-resolver")
            })
        {
            failures.push(format!(
                "{case}: expected a redacted resolver rejection before callbacks and sending"
            ));
        }
        return failures;
    }
    if spec["transformError"] == true || spec["protectedTransform"] == true {
        let result = &run["call"]["result"];
        if !run["requests"].as_array().unwrap().is_empty()
            || run["call"]["events"] != json!([["error"]])
            || result["callback_rejected"] != true
            || result["stop"] != "error"
            || result["text"] != ""
            || !result["id"].is_null()
            || result["error"].as_str().is_none_or(|error| {
                let phase = if spec["protectedTransform"] == true {
                    "header transform output touches the protected header 'authorization'"
                } else {
                    "header transform callback failed"
                };
                !error.contains(phase) || error.contains("private-fixture-hook")
            })
        {
            failures.push(format!(
                "{case}: expected a redacted callback failure before sending"
            ));
        }
        if *hooks != expected {
            failures.push(format!("{case}: expected only {expected:?}, saw {hooks:?}"));
        }
        return failures;
    }
    let requests = run["requests"].as_array().unwrap();
    expected.push(json!(["payload"]));
    expected.push(json!(["response", 200, "accepted"]));
    if !hooks.starts_with(&expected)
        || hooks[expected.len().min(hooks.len())..]
            .iter()
            .any(|row| row[0] != "raw")
    {
        failures.push(format!(
            "{case}: wrong resolver and callback order: {hooks:?}"
        ));
    }
    let path = if spec["resolverBase"] == true {
        "/unresolved/v1/responses"
    } else {
        "/fixture-responses/v1/responses"
    };
    let token = if spec["entry"] == "direct" {
        TOKEN
    } else {
        RESOLVED_TOKEN
    };
    if requests.len() != 1
        || requests[0]["path"] != path
        || requests[0]["auth"] != json!([["authorization", format!("Bearer {token}")]])
        || requests[0]["options_headers"] != spec["observeHeaders"]
        || run["call"]["result"]["text"] != "Hello"
        || run["call"]["result"]["stop"] != "stop"
    {
        failures.push(format!(
            "{case}: expected one authenticated request with the projected options"
        ));
    }
    failures
}

#[tokio::test]
async fn anthropic_http_and_sse() {
    observe("anthropic", WireApi::AnthropicMessages, "anthropic").await;
}
#[tokio::test]
async fn openai_chat_http_and_sse() {
    observe("chat", WireApi::OpenAiCompletions, "openai").await;
}
#[tokio::test]
async fn openai_responses_http_and_sse() {
    observe("responses", WireApi::OpenAiResponses, "openai").await;
}
#[tokio::test]
async fn azure_responses_http_and_sse() {
    observe("azure", WireApi::AzureOpenAiResponses, "azure").await;
}
#[tokio::test]
async fn gemini_http_and_sse() {
    observe("gemini", WireApi::GoogleGenerativeAi, "gemini").await;
}
#[tokio::test]
async fn vertex_http_and_sse() {
    observe("vertex", WireApi::GoogleVertex, "vertex").await;
}

#[tokio::test]
async fn bedrock_http_and_smithy_stream() {
    observe("bedrock", WireApi::BedrockConverseStream, "bedrock").await;
}
