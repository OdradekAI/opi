//! OAuth and federation observations at the native and built-in Models boundaries.

use super::*;
use opi_ai::providers::{
    anthropic::AnthropicProvider,
    collection::{BuiltinOverrides, register_builtin},
};
use wiremock::matchers::path;

const CASES: &str = include_str!("../../data/pi-1.6.1-anthropic-auth-wire.json");
const MODEL: &str = "claude-haiku-4-5";
const API_KEY: &str = "fixture-api-key";
const SUBSCRIPTION: &str = "sk-ant-oat-fixture-subscription";
const HEADER_TOKEN: &str = "sk-ant-oat-fixture-header-owned";
const ASSERTION: &str = "fixture-identity-jwt";
const SELECTORS: [(&str, &str); 2] = [
    ("user_profile_id", "anthropic-user-profile-id"),
    ("workspace_id", "anthropic-workspace-id"),
];
const OUTPUT_FIELDS: [&str; 2] = ["output_format", "output_config"];

#[tokio::test]
async fn anthropic_oauth_and_federation() {
    observe_cases(|spec| spec.get("expectedPayload").is_none()).await;
}

#[tokio::test]
async fn anthropic_beta_header_options() {
    observe_cases(|spec| {
        spec.get("expectedPayload").is_some()
            && spec["betaSources"] != true
            && spec.get("messagesPayload").is_none()
    })
    .await;
}

#[tokio::test]
async fn anthropic_beta_header_sources() {
    observe_cases(|spec| spec["betaSources"] == true && spec.get("messagesPayload").is_none())
        .await;
}

#[tokio::test]
async fn anthropic_messages_payload_selectors() {
    observe_cases(|spec| spec.get("messagesPayload").is_some() && spec.get("wireOutput").is_none())
        .await;
}

#[tokio::test]
async fn anthropic_messages_output_format() {
    observe_cases(|spec| spec.get("wireOutput").is_some()).await;
}

async fn observe_cases(selected: impl Fn(&Value) -> bool) {
    let cases: Value = serde_json::from_str(CASES).unwrap();
    let streams: Value = serde_json::from_str(FIXTURE).unwrap();
    let snapshot = std::env::var_os("OPI_PI_PROVIDER_SNAPSHOT").map(PathBuf::from);
    let mut observations = Vec::new();
    for (name, spec) in cases.as_object().unwrap() {
        if !selected(spec) {
            continue;
        }
        let server = loopback_peer().await;
        mount_auth(&server, &streams, spec).await;
        let rust = observe_auth(&server, spec).await;
        let requests = capture_auth(&server).await;
        if snapshot.is_some() {
            server.reset().await;
            mount_auth(&server, &streams, spec).await;
        }
        observations.push((name, server, json!({"calls": rust, "requests": requests})));
    }
    let upstream = if let Some(snapshot) = snapshot {
        let inputs: Vec<_> = observations
            .iter()
            .map(|(name, server, _)| (name, server.uri()))
            .collect();
        Some(
            upstream_observer(
                snapshot,
                "observe_anthropic_auth.mjs",
                [json!(inputs).to_string()],
            )
            .await,
        )
    } else {
        None
    };
    let mut regressions = Vec::new();
    for (name, server, rust) in observations {
        let pi = if let Some(upstream) = &upstream {
            Some(json!({"calls": upstream[name], "requests": capture_auth(&server).await}))
        } else {
            None
        };
        println!(
            "PROVIDER_WIRE {}",
            json!({
                "provider": "anthropic-auth", "case": name, "rust": rust, "pi": pi,
            })
        );
        // Run security and terminal assertions in ordinary Cargo invocations too.
        regressions.extend(check_auth(name, &cases[name], &rust));
    }
    assert!(regressions.is_empty(), "{}", regressions.join("\n"));
}

fn check_auth(name: &str, spec: &Value, rust: &Value) -> Vec<String> {
    let mut regressions = Vec::new();
    let expected = spec["calls"].as_array().unwrap();
    let calls = rust["calls"].as_array().unwrap();
    if calls.len() != expected.len() {
        regressions.push(format!(
            "{name} produced {} of {} calls",
            calls.len(),
            expected.len()
        ));
    }
    let reject_resolver = spec["rejectResolver"] == true;
    for (index, (call, status)) in calls.iter().zip(expected).enumerate() {
        let result = &call["result"];
        let stop = if status == 200 && !reject_resolver {
            "stop"
        } else {
            "error"
        };
        if result["stop"] != stop
            || result["secret_in_error"] == true
            || result["beta_in_error"] == true
            || result["selector_in_error"] == true
        {
            regressions.push(format!(
                "{name} expected terminal {stop} and a redacted failure: {result}"
            ));
        }
        if spec.get("wireOutput").is_some()
            && (result["format_conflict"] != (status == 0) || result["format_in_error"] != false)
        {
            regressions.push(format!(
                "{name} expected a redacted output format outcome: {result}"
            ));
        }
        if let Some(payload) = spec["expectedPayload"].get(index) {
            let mut expected_hooks = Vec::new();
            if spec["betaSources"] == true && spec["direct"] != true {
                expected_hooks.push(json!(["resolver"]));
            }
            if !reject_resolver {
                if let Some(options) = spec["transformInput"].get(index) {
                    expected_hooks.push(json!(["headers", options]));
                }
                expected_hooks.push(if spec.get("messagesPayload").is_some() {
                    json!(["payload", payload, {}])
                } else {
                    json!(["payload", payload])
                });
            }
            let hooks = call["hooks"].as_array().unwrap();
            if !hooks.starts_with(&expected_hooks) || (reject_resolver && hooks != &expected_hooks)
            {
                regressions.push(format!(
                    "{name} hooks {hooks:?} did not start with {expected_hooks:?}"
                ));
            }
        }
    }
    let (grants, messages): (Vec<_>, Vec<_>) = rust["requests"]
        .as_array()
        .unwrap()
        .iter()
        .partition(|request| request["path"].as_str().unwrap().ends_with("/oauth/token"));
    if grants.len() as u64 != spec["grants"].as_u64().unwrap_or(0)
        || messages.len()
            != usize::from(spec["retryGeneration"] == true)
                + expected
                    .iter()
                    .filter(|status| **status != 0 && !reject_resolver)
                    .count()
    {
        regressions.push(format!(
            "{name} sent {} grants and {} Messages requests",
            grants.len(),
            messages.len()
        ));
    }
    for request in grants {
        if request["authorization"] != "absent" || request["api_key"] != "absent" {
            regressions.push(format!(
                "{name} leaked generation authentication to the grant endpoint"
            ));
        }
        if request["selectors"] != json!([null, null]) {
            regressions.push(format!(
                "{name} sent Messages selectors to the grant endpoint"
            ));
        }
    }
    for (index, request) in messages.into_iter().enumerate() {
        let beta = spec["wireBeta"].get(index).unwrap_or(&spec["wireBeta"]);
        let count = u64::from(!beta.is_null());
        if request["beta"] != *beta
            || request["beta_count"] != count
            || request["body"].get("betas").is_some()
        {
            regressions.push(format!("{name} did not project the selected beta header"));
        }
        let selectors = spec["wireSelectors"]
            .get(index)
            .cloned()
            .unwrap_or(json!([null, null]));
        if request["selectors"] != selectors
            || SELECTORS
                .iter()
                .any(|(field, _)| request["body"].get(field).is_some())
        {
            regressions.push(format!(
                "{name} request {index} did not project the selected Messages headers"
            ));
        }
        if let Some(expected) = spec["wireOutput"].get(index) {
            let sent = output_fields(&request["body"]);
            if sent != *expected {
                regressions.push(format!(
                    "{name} request {index} output: expected {expected}, observed {sent}"
                ));
            }
        }
    }
    regressions
}

pub(super) fn output_fields(body: &Value) -> Value {
    Value::Object(
        OUTPUT_FIELDS
            .iter()
            .filter_map(|field| {
                body.get(field)
                    .map(|value| ((*field).into(), value.clone()))
            })
            .collect(),
    )
}

struct AnthropicFixtureResolver {
    auth: ResolvedAuth,
    headers: Vec<Vec<(String, Option<String>)>>,
    hooks: Arc<Mutex<Vec<Value>>>,
    calls: AtomicUsize,
}

impl AuthResolver for AnthropicFixtureResolver {
    fn resolve(&self) -> BoxAuthFuture<'_, Result<ResolvedAuth, ProviderError>> {
        Box::pin(async {
            self.hooks.lock().unwrap().push(json!(["resolver"]));
            Ok(self.auth.clone())
        })
    }

    fn resolve_scoped_chat<'a>(
        &'a self,
        model: Option<&'a ModelInfo>,
        _env: &'a AuthEnv,
    ) -> BoxAuthFuture<'a, Result<ResolvedChatAuth, ProviderError>> {
        Box::pin(async move {
            let model = model.expect("Anthropic request model");
            assert_eq!(model.wire_api, WireApi::AnthropicMessages);
            assert_eq!(model.base_url, self.auth.base_url);
            let index = self.calls.fetch_add(1, Ordering::SeqCst);
            let headers = self.headers[index].clone();
            let output = ResolvedChatAuth::new(self.resolve().await?, headers);
            assert!(!format!("{output:?}").contains("private-fixture-beta"));
            Ok(output)
        })
    }
}

async fn observe_auth(server: &MockServer, spec: &Value) -> Vec<Value> {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("fixture-identity.jwt");
    match spec["identity"].as_str() {
        Some("missing") => (),
        Some("large") => std::fs::write(&file, "x".repeat(16 * 1024 + 1)).unwrap(),
        Some("empty") => std::fs::write(&file, "\n ").unwrap(),
        _ => std::fs::write(&file, format!(" \t{ASSERTION}\n")).unwrap(),
    }
    let mut env = vec![
        ("ANTHROPIC_FEDERATION_RULE_ID", "fixture-rule"),
        ("ANTHROPIC_ORGANIZATION_ID", "fixture-org"),
        ("ANTHROPIC_IDENTITY_TOKEN_FILE", file.to_str().unwrap()),
    ];
    if spec["optionalIds"] == true {
        env.extend([
            ("ANTHROPIC_SERVICE_ACCOUNT_ID", "fixture-service"),
            ("ANTHROPIC_WORKSPACE_ID", "fixture-workspace"),
        ]);
    }
    if spec["auth"] != "federation" {
        env.push(("ANTHROPIC_API_KEY", API_KEY));
    }
    if matches!(spec["auth"].as_str(), Some("subscription" | "header")) {
        env.push(("ANTHROPIC_OAUTH_TOKEN", SUBSCRIPTION));
    }
    if spec["auth"] == "header" {
        env.push(("ANTHROPIC_AUTH_TOKEN", HEADER_TOKEN));
    }
    let mut client = HttpClientBuilder::new().redirects(opi_ai::http::RedirectPolicy::None);
    let origin = if spec["unsafeEndpoint"] == true {
        // Any accidental HTTP request still reaches the controlled peer.
        client = client.proxy(ProxyConfig {
            url: Some(server.uri()),
            no_proxy: None,
        });
        format!("http://non-loopback.invalid:{}", server.address().port())
    } else {
        server.uri()
    };
    let endpoint = origin + spec["basePath"].as_str().unwrap_or_default();
    let client = Arc::new(client.build().unwrap());
    let mut model = ModelInfo::new(
        MODEL,
        "Fixture Claude",
        WireApi::AnthropicMessages,
        ModelCapabilities::new(200_000, 8192)
            .with_streaming(true)
            .with_cache_control(true),
    )
    .with_base_url(endpoint.clone())
    .with_compat(WireCompat::AnthropicMessages(AnthropicMessagesCompat {
        send_session_affinity_headers: Some(spec.get("affinity").is_some()),
        supports_eager_tool_input_streaming: spec["toolInput"] == "eager",
        ..Default::default()
    }))
    .unwrap();
    let hooks = Arc::new(Mutex::new(Vec::new()));
    let beta_sources = spec["betaSources"] == true;
    let mut models = Models::new();
    let native = if beta_sources || spec["direct"] == true || spec["resolvedNative"] == true {
        let headers = match opi_ai::ProviderHeaders::try_for_anthropic_messages(fixture_headers(
            &spec["providerHeaders"],
        )) {
            Ok(headers) => headers,
            Err(error) => {
                println!("provider configuration rejected the fixture: {error}");
                return Vec::new();
            }
        };
        let provider = AnthropicProvider::for_route(
            "anthropic".into(),
            vec![model.clone()],
            Some(endpoint.clone()),
            headers,
            client,
            false,
        );
        let resolver: Arc<dyn AuthResolver> = if beta_sources {
            let mut auth = fixture_auth(WireApi::AnthropicMessages);
            auth.base_url = Some(endpoint);
            auth.secret = match spec["auth"].as_str().unwrap() {
                "subscription" => SUBSCRIPTION,
                "key" => API_KEY,
                "federation" => {
                    auth.scheme = AuthScheme::AnthropicFederation;
                    ""
                }
                _ => unreachable!("fixture uses key, subscription or federation"),
            }
            .into();
            auth.env = env
                .iter()
                .map(|(name, value)| ((*name).into(), (*value).into()))
                .collect();
            Arc::new(AnthropicFixtureResolver {
                auth,
                headers: spec["calls"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .enumerate()
                    .map(|(index, _)| fixture_header_options(&spec["resolverHeaders"][index]))
                    .collect(),
                hooks: hooks.clone(),
                calls: AtomicUsize::new(0),
            })
        } else {
            Arc::new(StaticAuthResolver::new(
                AuthScheme::ApiKey,
                SUBSCRIPTION.into(),
            ))
        };
        if spec["retryGeneration"] == true {
            models
                .register_route(
                    Box::new(provider),
                    resolver,
                    AuthProvenanceSource::Static,
                    Default::default(),
                )
                .unwrap();
            None
        } else {
            let api = AnthropicMessagesChatApi::new(Arc::new(provider), model.clone()).unwrap();
            let handle = models
                .register_chat_api(Arc::new(api), resolver, AuthProvenanceSource::Static)
                .unwrap();
            (!beta_sources || spec["direct"] == true || spec["resolvedNative"] == true)
                .then(|| handle.options(AnthropicMessagesOptions::default()))
        }
    } else {
        let mut overrides = BuiltinOverrides::default();
        overrides.base_urls.insert("anthropic".into(), endpoint);
        register_builtin(
            &mut models,
            OwnedRecordingContext::new(&env),
            client,
            &overrides,
        )
        .unwrap();
        None
    };
    model.headers = fixture_header_options(&spec["modelHeaders"]);
    let record = ChatModelRecord::new("anthropic", model);
    let mut calls = Vec::new();
    for index in 0..spec["calls"].as_array().unwrap().len() {
        if index == 1 && spec["removeIdentity"] == true {
            std::fs::remove_file(&file).unwrap();
        }
        let mut request = base_request(&format!("anthropic:{MODEL}"));
        let tools = if spec.get("toolInput").is_some() {
            vec![ToolDef {
                name: "read".into(),
                description: "Read a value".into(),
                input_schema: json!({"type": "object", "properties": {"value": {"type": "string"}}, "required": ["value"]}),
                constrained_sampling: None,
            }]
        } else {
            vec![]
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
        request.timeout = Some(Duration::from_secs(5));
        request.cache_retention = CacheRetention::Disabled;
        if spec.get("affinity").is_some() {
            request.session_id = Some("fixture-session".into());
            if spec["affinity"] == "short" {
                request.cache_retention = CacheRetention::Short;
            }
        }
        let (payload, response, raw) = (hooks.clone(), hooks.clone(), hooks.clone());
        let replacement = spec.get("payloadBetas").cloned();
        let remove = spec["removeBetas"] == true;
        let messages_payload = spec["messagesPayload"].get(index).cloned();
        let observe_selectors = messages_payload.is_some();
        request.callbacks = RequestCallbacks::new()
            .with_async_on_payload(move |mut body| {
                let payload = payload.clone();
                let replacement = replacement.clone();
                let fields = messages_payload.clone();
                async move {
                    if let Some(fields) = fields {
                        let incoming: serde_json::Map<_, _> = SELECTORS
                            .iter()
                            .filter_map(|(field, _)| {
                                body.get(field)
                                    .map(|value| ((*field).into(), value.clone()))
                            })
                            .collect();
                        payload
                            .lock()
                            .unwrap()
                            .push(json!(["payload", body["betas"], incoming]));
                        body.as_object_mut()
                            .unwrap()
                            .extend(fields.as_object().unwrap().clone());
                    } else {
                        payload
                            .lock()
                            .unwrap()
                            .push(json!(["payload", body["betas"]]));
                    }
                    if remove {
                        body.as_object_mut().unwrap().shift_remove("betas");
                    }
                    if let Some(replacement) = replacement {
                        body["betas"] = replacement;
                    }
                    Ok(Some(body))
                }
            })
            .with_on_response(Arc::new(move |status, headers| {
                let marker = headers
                    .iter()
                    .find(|(name, _)| name == "x-wire-fixture")
                    .map(|(_, value)| value);
                response
                    .lock()
                    .unwrap()
                    .push(json!(["response", status, marker]));
                Ok(())
            }))
            .with_on_raw(Arc::new(move |event| {
                raw.lock().unwrap().push(json!(["raw", event["type"]]));
                Ok(())
            }));
        if spec.get("headers").is_some() {
            request.callbacks = request
                .callbacks
                .with_chat_headers(fixture_header_options(&spec["headers"]));
        }
        if let Some(output) = spec["transforms"].get(index) {
            let output = (output != true).then(|| fixture_header_options(output));
            let observed = hooks.clone();
            request.callbacks = request
                .callbacks
                .with_chat_header_transform(move |headers| {
                    let transformed = output.clone();
                    let observed = observed.clone();
                    async move {
                        let observed_options: serde_json::Map<_, _> = headers
                            .iter()
                            .filter(|(name, _)| {
                                name.eq_ignore_ascii_case("anthropic-beta")
                                    || observe_selectors
                                        && SELECTORS
                                            .iter()
                                            .any(|(_, header)| name.eq_ignore_ascii_case(header))
                            })
                            .map(|(name, value)| (name.clone(), json!(value)))
                            .collect();
                        observed
                            .lock()
                            .unwrap()
                            .push(json!(["headers", observed_options]));
                        Ok(transformed.unwrap_or(headers))
                    }
                });
        }
        let mut events = Vec::new();
        let result = if spec["retryGeneration"] == true {
            let prepared = models
                .prepare_call_with_policy(
                    &request.model.clone(),
                    request,
                    AcquisitionPolicy::with_max_retries(1),
                )
                .await
                .unwrap();
            loop {
                let mut stream = ChatStream::new(prepared.start_attempt().unwrap());
                drain(&mut stream, &mut events, &Notify::new()).await;
                let result = stream.result().await;
                let Some(retry) = prepared.retry_admission().filter(|_| result.is_err()) else {
                    break result;
                };
                assert_eq!(events, [json!(["error"])]);
                events.clear();
                tokio::time::sleep(Duration::from_millis(retry.delay_ms)).await;
            }
        } else {
            let mut call = if let Some(native) = &native {
                if spec["direct"] == true {
                    let mut auth = fixture_auth(WireApi::AnthropicMessages);
                    auth.secret = SUBSCRIPTION.into();
                    models.stream_direct(record.clone(), request, native.clone(), auth)
                } else {
                    models.stream(record.clone(), request, native.clone())
                }
            } else {
                models.stream_simple(record.clone(), request, Default::default())
            };
            drain(&mut call, &mut events, &Notify::new()).await;
            call.result_after_cleanup().await
        };
        let (message, error, kind) = match &result {
            Ok(message) => (message, String::new(), None),
            Err(failure) => {
                let cause = failure.cause();
                let kind = match cause {
                    ProviderError::AuthFailed(_) | ProviderError::CredentialNeeded { .. } => "auth",
                    ProviderError::Config(_) => "config",
                    ProviderError::RequestFailed(_) | ProviderError::CallbackPhase(_) => "request",
                    _ => "other",
                };
                (failure.message(), cause.to_string(), Some(kind))
            }
        };
        let lower = error.to_ascii_lowercase();
        let secret_in_error = [
            ASSERTION,
            "fixture-federated-access",
            "sk-ant-oat-fixture",
            API_KEY,
            "fixture-other-key",
        ]
        .iter()
        .any(|secret| error.contains(secret));
        let grant_status = spec["grantStatus"]
            .as_u64()
            .filter(|status| error.contains(&format!("HTTP {status}")));
        let mut call = json!({"events": events, "hooks": std::mem::take(&mut *hooks.lock().unwrap()), "result": {
            "stop": message.stop_reason, "text": message_text(message), "id": message.response_id,
            "has_error": !error.is_empty(), "kind": kind,
            "beta_in_error": error.contains("private-fixture-beta"),
            "selector_in_error": error.contains("private-fixture-selector"),
            "secret_in_error": secret_in_error,
            "grant_id": error.contains("fixture-grant-id"), "grant_status": grant_status,
            "blocked_endpoint": lower.contains("https") || lower.contains("loopback"),
        }});
        if spec.get("wireOutput").is_some() {
            call["result"]["format_conflict"] = json!(is_output_format_conflict(&error));
            call["result"]["format_in_error"] = json!(error.contains("private-fixture-format"));
        }
        calls.push(call);
    }
    calls
}

pub(super) fn is_output_format_conflict(error: &str) -> bool {
    error.contains("Both output_format and output_config.format were provided.")
}

async fn mount_auth(server: &MockServer, streams: &Value, spec: &Value) {
    let prefix = spec["basePath"]
        .as_str()
        .unwrap_or_default()
        .trim_end_matches('/');
    let grant_status = spec["grantStatus"].as_u64().unwrap_or(200) as u16;
    let grant_result = spec["grantResult"].as_str().unwrap_or_default().to_owned();
    let recover = spec["recoverGrant"] == true;
    let grants = AtomicUsize::new(0);
    Mock::given(method("POST")).and(path(format!("{prefix}/v1/oauth/token")))
        .respond_with(move |_: &wiremock::Request| {
            let index = grants.fetch_add(1, Ordering::SeqCst);
            let status = if recover && index > 0 { 200 } else { grant_status };
            let response = ResponseTemplate::new(status).insert_header("request-id", "fixture-grant-id");
            if status != 200 {
                return response.set_body_json(json!({"message": "fixture grant rejected", "assertion": ASSERTION}));
            }
            if grant_result == "invalid-json" {
                return response.set_body_raw("{", "application/json");
            }
            let mut body = json!({"access_token": format!("fixture-federated-access-{}", index + 1), "expires_in": 3600, "token_type": "Bearer"});
            match grant_result.as_str() {
                "bad-type" => body["token_type"] = json!("Basic"),
                "bad-expiry" => body["expires_in"] = json!("Infinity"),
                "empty-token" => body["access_token"] = json!(""),
                _ => (),
            }
            response.set_body_json(body)
        }).mount(server).await;
    let generation = AtomicUsize::new(0);
    let deny = spec["denyGeneration"].as_u64().map(|value| value as usize);
    let retry_generation = spec["retryGeneration"] == true;
    let reply = fixture_stream(streams, "anthropic", "success");
    Mock::given(method("POST")).and(path(format!("{prefix}/v1/messages")))
        .respond_with(move |_: &wiremock::Request| {
            let index = generation.fetch_add(1, Ordering::SeqCst);
            if retry_generation && index == 0 {
                return ResponseTemplate::new(503)
                    .insert_header("retry-after-ms", "1")
                    .insert_header("x-wire-fixture", "rejected")
                    .set_body_json(json!({"error": {"type": "overloaded_error", "message": "fixture retry"}}));
            }
            if deny == Some(index) {
                return ResponseTemplate::new(401).insert_header("x-wire-fixture", "rejected")
                    .set_body_json(json!({"error": {"type": "authentication_error", "message": "fixture access rejected"}}));
            }
            reply.clone()
        }).mount(server).await;
}

async fn capture_auth(server: &MockServer) -> Vec<Value> {
    let authority = server.address().to_string();
    server.received_requests().await.unwrap().iter().map(|request| {
        let value = |name| wire_header(&request.headers, name);
        let auth = match value("authorization").as_ref().and_then(Value::as_str) {
            Some("Bearer sk-ant-oat-fixture-subscription") => "subscription",
            Some("Bearer sk-ant-oat-fixture-header-owned") => "header-owned",
            Some("Bearer fixture-federated-access-1") => "federated-1",
            Some("Bearer fixture-federated-access-2") => "federated-2",
            None if value("authorization").is_none() => "absent",
            _ => "unexpected",
        };
        let key = match value("x-api-key").as_ref().and_then(Value::as_str) {
            Some(API_KEY) => "fixture-key",
            Some("fixture-other-key") => "other-fixture-key",
            None if value("x-api-key").is_none() => "absent",
            _ => "unexpected",
        };
        let mut body = request.body_json::<Value>().unwrap();
        if let Some(assertion) = body.get_mut("assertion") {
            *assertion = json!(if assertion == ASSERTION { "fixture-assertion" } else { "unexpected" });
        }
        json!({
            "method": request.method.as_str(), "path": request.url.path(), "query": request.url.query(),
            "host_matches_peer": request.headers.get("host").and_then(|value| value.to_str().ok()) == Some(authority.as_str()),
            "authorization": auth, "api_key": key, "beta": value("anthropic-beta"),
            "beta_count": request.headers.get_all("anthropic-beta").iter().count(),
            "selectors": SELECTORS.map(|(_, header)| value(header)),
            "version": value("anthropic-version"),
            "user_agent": value("user-agent"), "app": value("x-app"), "content_type": value("content-type"),
            "accept": value("accept"), "browser_access": value("anthropic-dangerous-direct-browser-access"),
            "affinity": value("x-session-affinity"), "body": body,
        })
    }).collect()
}
