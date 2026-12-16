use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use opi_ai::auth::{ApiKeyCredential, AuthEnv, Credential, ResolvedChatAuth};
use opi_ai::callbacks::RequestCallbacks;
use opi_ai::mutation::{MutationOutcome, delete_mutation, write_mutation};
use opi_ai::provider::{CacheRetention, Request};
use opi_ai::{
    AuthProvenanceSource, ChatModelRecord, ChatStream, CredentialStore, Models, ModelsError,
    SimpleOptions,
};
use opi_coding_agent::config::load_config_file;
use opi_coding_agent::credential_store::{
    CredentialResolver, FakeKeyringBackend, KeychainCredentialStore,
};
use opi_coding_agent::provider_factory::{build_harness_collection, build_runtime_route_for_tests};
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[path = "configured_auth/explicit_key.rs"]
mod explicit_key;

const FIXTURE: &str = include_str!("pi-1.6.1-configured-auth.json");
const PROVIDER: &str = "configured-auth";
const MODEL: &str = "configured-auth:fixture";
const KEY_ENV: &str = "OPI_CONFIGURED_KEY";

const RESPONSES: &str = concat!(
    "data: {\"type\":\"response.created\",\"response\":{\"id\":\"fixture-id\",\"model\":\"fixture\"}}\n\n",
    "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"fixture-id\",\"status\":\"completed\",\"output\":[],\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n",
);
const COMPLETIONS: &str = concat!(
    "data: {\"object\":\"chat.completion.chunk\",\"id\":\"fixture-id\",\"created\":0,\"model\":\"fixture\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"ok\"},\"finish_reason\":null}]}\n\n",
    "data: {\"object\":\"chat.completion.chunk\",\"id\":\"fixture-id\",\"created\":0,\"model\":\"fixture\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
    "data: [DONE]\n\n",
);
const MESSAGES: &str = concat!(
    "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"fixture-id\",\"model\":\"fixture\",\"usage\":{\"input_tokens\":1,\"output_tokens\":0}}}\n\n",
    "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\n",
    "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
);
const WIRES: [(&str, &str, &str); 3] = [
    ("openai-responses", "/v1/responses", RESPONSES),
    ("openai-completions", "/v1/chat/completions", COMPLETIONS),
    ("anthropic-messages", "/v1/messages", MESSAGES),
];

fn toml_headers(headers: &Value) -> String {
    headers
        .as_object()
        .unwrap()
        .iter()
        .map(|(name, value)| format!("{} = {value}", json!(name)))
        .collect::<Vec<_>>()
        .join(", ")
}

fn models(
    root: &Path,
    origin: &str,
    api: &str,
    fixture: &Value,
    store: Arc<KeychainCredentialStore>,
    lookup: opi_coding_agent::credential_store::EnvLookup,
) -> Arc<Models> {
    let scheme = if api == "anthropic-messages" {
        "api-key"
    } else {
        "bearer"
    };
    let config_path = super::write_config(
        root,
        "config.toml",
        &format!(
            r#"
[defaults]
model = "{MODEL}"
[providers.custom.{PROVIDER}]
base_url = "{origin}"
api = "{api}"
auth_scheme = "{scheme}"
api_key_env = "{KEY_ENV}"
headers = {{ {} }}
[[providers.custom.{PROVIDER}.models]]
id = "fixture"
context_window = 8192
max_output_tokens = 256
headers = {{ {} }}
"#,
            toml_headers(&fixture["providerHeaders"]),
            toml_headers(&fixture["modelHeaders"]),
        ),
    );
    let resolver = CredentialResolver::new(Arc::clone(&store), lookup);
    let (provider, auth) = build_runtime_route_for_tests(
        &load_config_file(&config_path).unwrap(),
        PROVIDER,
        &resolver,
    )
    .unwrap();
    build_harness_collection(
        vec![(provider, auth)],
        vec![],
        vec![],
        PROVIDER,
        Some(store),
    )
}

fn request() -> Request {
    Request {
        projection: Default::default(),
        transport: Default::default(),
        model: MODEL.into(),
        context: opi_ai::transcript::normalize_context(Default::default()).unwrap(),
        max_tokens: None,
        temperature: None,
        sampling_params: None,
        thinking: Default::default(),
        stop_sequences: vec![],
        metadata: None,
        cancel: Default::default(),
        timeout: None,
        extra_headers: vec![],
        cache_retention: CacheRetention::Disabled,
        session_id: None,
        telemetry_context: None,
        callbacks: Default::default(),
    }
}

async fn pi_observations(root: &Path, origin: &str, api: &str, sample: &str) -> Option<Value> {
    let release = std::env::var_os("OPI_PI_PROVIDER_SNAPSHOT")?;
    let source = std::env::var_os("OPI_PI_CONFIGURED_AUTH_SOURCE")
        .expect("pinned Pi product source with installed deps");
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join(
        "../../scripts/pi-sdk-conformance/differential/tools/auth/observe_configured_auth.mjs",
    );
    let mut command = tokio::process::Command::new("node");
    command
        .args([
            "--experimental-transform-types",
            "--disable-warning=ExperimentalWarning",
        ])
        .arg(script)
        .arg(release)
        .arg(source)
        .arg(origin)
        .arg(root)
        .arg(api)
        .arg(sample)
        .kill_on_drop(true)
        .env_clear();
    for name in ["PATH", "SYSTEMROOT", "WINDIR", "TEMP", "TMP", "TMPDIR"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command
        .env("PI_OFFLINE", "1")
        .env("PI_CODING_AGENT_DIR", root);
    let output = tokio::time::timeout(Duration::from_secs(30), command.output())
        .await
        .unwrap()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Some(serde_json::from_slice(&output.stdout).unwrap())
}

fn peer_headers(requests: &[wiremock::Request]) -> Vec<Value> {
    requests
        .iter()
        .map(|request| {
            let headers = request
                .headers
                .iter()
                .filter(|(name, _)| {
                    name.as_str().starts_with("x-configured-") || *name == "authorization" || *name == "x-api-key"
                })
                .map(|(name, value)| (name.as_str(), value.to_str().unwrap()))
                .collect::<BTreeMap<_, _>>();
            let body: Value = request.body_json().unwrap();
            json!({"path": request.url.path(), "headers": headers, "model": body["model"], "cache_key": body["prompt_cache_key"]})
        })
        .collect()
}

#[tokio::test]
async fn configured_header_templates_are_resolved_for_each_call() {
    let fixture: Value = serde_json::from_str(FIXTURE).unwrap();
    for (api, endpoint, response) in WIRES {
        compare_configured_calls(&fixture, api, endpoint, response).await;
    }
}

#[test]
fn configured_model_headers_reject_managed_fields() {
    let root = tempfile::tempdir().unwrap();
    for name in [
        "authorization",
        "x-api-key",
        "content-length",
        "x-amz-security-token",
    ] {
        let path = super::write_config(
            root.path(),
            "config.toml",
            &format!(
                r#"
[providers.custom.configured-auth]
base_url = "https://fixture.invalid"
api = "openai-responses"
[[providers.custom.configured-auth.models]]
id = "fixture"
context_window = 8192
max_output_tokens = 256
headers = {{ "{name}" = "$OPI_CONFIGURED_KEY" }}
"#
            ),
        );
        let error = load_config_file(&path).unwrap_err();
        assert!(
            matches!(
                error,
                opi_coding_agent::config::ConfigError::InvalidCustomProvider { .. }
            ),
            "{error}"
        );
        assert!(!format!("{error:?}").contains("$OPI_CONFIGURED_KEY"));
    }
}

#[tokio::test]
async fn configured_auth_keeps_transport_headers_out_of_the_editable_options() {
    let root = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(RESPONSES),
        )
        .expect(1)
        .mount(&server)
        .await;
    let store = Arc::new(KeychainCredentialStore::new(
        Box::new(FakeKeyringBackend::new()),
        root.path().into(),
    ));
    let fixture = json!({
        "providerHeaders": {
            "Cookie": "fixture=static",
            "X-Configured-Provider": "!literal $OPI_CONFIGURED_PROVIDER"
        },
        "modelHeaders": {}
    });
    let models = models(
        root.path(),
        &server.uri(),
        "openai-responses",
        &fixture,
        store,
        Arc::new(|name| (name == KEY_ENV).then(|| "fixture-key".into())),
    );
    let record = ChatModelRecord::new(PROVIDER, models.get_model(PROVIDER, "fixture").unwrap());
    let mut request = request();
    request.callbacks = RequestCallbacks::new().with_chat_header_transform(|options| async move {
        assert!(
            !options
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case("cookie"))
        );
        assert!(
            !options
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case("authorization"))
        );
        Ok(options)
    });
    models
        .complete_simple(record, request, SimpleOptions::default())
        .await
        .unwrap();
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests[0].headers["cookie"], "fixture=static");
    assert_eq!(requests[0].headers["authorization"], "Bearer fixture-key");
    assert_eq!(
        requests[0].headers["x-configured-provider"],
        "!literal $OPI_CONFIGURED_PROVIDER"
    );
    server.verify().await;
}

fn auth_env(value: &Value) -> AuthEnv {
    value
        .as_object()
        .into_iter()
        .flatten()
        .map(|(name, value)| {
            (
                name.clone(),
                SecretString::from(value.as_str().unwrap().to_owned()),
            )
        })
        .collect()
}

fn auth_observation(
    result: Result<Option<ResolvedChatAuth>, ModelsError>,
    missing: Option<&str>,
) -> Value {
    match result {
        Ok(Some(resolved)) => {
            assert!(missing.is_none());
            let debug = format!("{resolved:?}");
            assert!(
                !debug.contains("fixture-") && !debug.contains("client-"),
                "{debug}"
            );
            let auth = resolved.auth();
            let stored = matches!(
                auth.provenance.source,
                AuthProvenanceSource::CredentialStore { .. }
            );
            let headers: BTreeMap<_, _> = resolved.headers().iter().map(|(k, v)| (k, v)).collect();
            let env: BTreeMap<_, _> = auth
                .env
                .iter()
                .map(|(k, v)| (k, v.expose_secret()))
                .collect();
            json!({"key": auth.secret.expose_secret(), "stored": stored, "headers": headers, "env": env})
        }
        Err(error) => {
            let missing = missing.expect("unexpected auth failure");
            assert!(
                matches!(error, ModelsError::AuthResolution { .. }),
                "{error}"
            );
            let diagnostic = format!("{error:?} {error}");
            assert!(
                diagnostic.contains(missing) && !diagnostic.contains("fixture-"),
                "{diagnostic}"
            );
            json!({"missing": missing})
        }
        Ok(None) => panic!("the credential is configured"),
    }
}

async fn compare_configured_calls(fixture: &Value, api: &str, endpoint: &str, response: &str) {
    let server = MockServer::start().await;
    let attempts = AtomicUsize::new(0);
    let success_response = ResponseTemplate::new(200)
        .insert_header("content-type", "text/event-stream")
        .set_body_string(response);
    Mock::given(method("POST"))
        .and(path(endpoint))
        .respond_with(move |req: &wiremock::Request| {
            if req
                .headers
                .get("x-configured-case")
                .is_some_and(|value| value == "scoped-retry")
                && attempts.fetch_add(1, Ordering::SeqCst).is_multiple_of(2)
            {
                return ResponseTemplate::new(503)
                    .insert_header("retry-after", "0")
                    .set_body_string("controlled retry");
            }
            success_response.clone()
        })
        .mount(&server)
        .await;
    let root = tempfile::tempdir().unwrap();
    let ambient = Arc::new(RwLock::new(BTreeMap::<String, String>::new()));
    let env = ambient.clone();
    let origin = server.uri();
    let store = Arc::new(KeychainCredentialStore::new(
        Box::new(FakeKeyringBackend::new()),
        root.path().into(),
    ));
    let models = models(
        root.path(),
        &origin,
        api,
        fixture,
        Arc::clone(&store),
        Arc::new(move |name| env.read().unwrap().get(name).cloned()),
    );
    let model = models.get_model(PROVIDER, "fixture").unwrap();
    assert!(
        model.headers.is_empty(),
        "credential templates are separate from the catalog"
    );
    let record = ChatModelRecord::new(PROVIDER, model);
    let mut rust = Vec::new();
    for row in fixture["cases"].as_array().unwrap() {
        let mut values: BTreeMap<String, String> =
            serde_json::from_value(row["ambient"].clone()).unwrap();
        values.insert(KEY_ENV.to_owned(), "fixture-ambient-key".into());
        *ambient.write().unwrap() = values;
        let mutation = if row.get("stored").is_some() {
            write_mutation(Credential::ApiKey(ApiKeyCredential::new(
                Some(SecretString::from("fixture-stored-key")),
                auth_env(&row["stored"]),
            )))
        } else {
            delete_mutation()
        };
        let receipt = store.modify(PROVIDER, mutation).await.unwrap();
        assert!(!matches!(
            receipt.outcome,
            MutationOutcome::Failed { .. } | MutationOutcome::Unknown { .. }
        ));

        let expected = &row["expected"];
        let missing = expected["missing"].as_str();
        let provider_missing = missing.filter(|_| expected.get("provider").is_none());
        let scope = auth_env(&row["env"]);
        let mut request = request().with_auth_env(scope.clone());
        request.session_id = Some("configured-auth-session".into());
        let provider = auth_observation(
            models
                .get_chat_auth(PROVIDER, None, &scope, &request.cancel)
                .await,
            provider_missing,
        );
        let model = auth_observation(
            models
                .get_chat_auth(PROVIDER, Some(record.info()), &scope, &request.cancel)
                .await,
            missing,
        );
        assert!(provider["headers"].get("x-configured-model").is_none());
        if missing.is_none() {
            assert_eq!(provider["key"], expected["key"]);
            assert_eq!(
                provider["headers"]["X-Configured-Provider"],
                expected["provider"]
            );
            assert_eq!(model["headers"]["x-configured-model"], expected["model"]);
            assert_eq!(model["headers"]["x-configured-shared"], expected["model"]);
            assert!(model["headers"].get("X-Configured-Shared").is_none());
        }
        let callbacks = Arc::new(Mutex::new(Vec::new()));
        let payload = Arc::clone(&callbacks);
        let mut headers = vec![(
            "x-configured-case".into(),
            Some(row["id"].as_str().unwrap().into()),
        )];
        headers.extend(
            row["headers"]
                .as_object()
                .into_iter()
                .flatten()
                .map(|(name, value)| (name.clone(), value.as_str().map(str::to_owned))),
        );
        request.callbacks = request
            .callbacks
            .with_chat_headers(headers)
            .with_async_on_payload(move |_| {
                let payload = Arc::clone(&payload);
                async move {
                    payload.lock().unwrap().push(json!("payload"));
                    Ok(None)
                }
            });
        if row["transform"] == true {
            let seen = Arc::clone(&callbacks);
            request.callbacks = request
                .callbacks
                .with_chat_header_transform(move |mut headers| {
                    let seen = Arc::clone(&seen);
                    async move {
                        tokio::task::yield_now().await;
                        let selected: BTreeMap<_, _> = headers
                            .iter()
                            .filter(|(name, _)| {
                                name.to_ascii_lowercase().starts_with("x-configured-")
                            })
                            .map(|(name, value)| (name, value))
                            .collect();
                        seen.lock().unwrap().push(json!({"transform": selected}));
                        headers.retain(|(name, _)| !name.eq_ignore_ascii_case("x-configured-drop"));
                        headers.push(("x-configured-transformed".into(), Some("yes".into())));
                        Ok(headers)
                    }
                });
        }
        let before = server.received_requests().await.unwrap().len();
        let success = if row["id"] == "scoped-retry" {
            let policy = opi_ai::retry::AcquisitionPolicy::with_max_retries(1);
            let call = models
                .prepare_call_with_policy(MODEL, request, policy)
                .await
                .unwrap();
            let first = ChatStream::new(call.start_attempt().unwrap())
                .result()
                .await;
            assert!(first.is_err());
            let admitted = call
                .retry_admission()
                .expect("one retry is admitted after the 503");
            tokio::time::sleep(Duration::from_millis(admitted.delay_ms)).await;
            ChatStream::new(call.start_attempt().unwrap())
                .result()
                .await
                .is_ok()
        } else {
            models
                .complete_simple(record.clone(), request, SimpleOptions::default())
                .await
                .is_ok()
        };
        let after = server.received_requests().await.unwrap();
        assert_eq!(success, missing.is_none(), "{api} {}", row["id"]);
        assert_eq!(json!(after.len() - before), expected["requests"]);
        let callbacks = callbacks.lock().unwrap().clone();
        if missing.is_some() {
            assert!(callbacks.is_empty());
        }
        for request in &peer_headers(&after[before..]) {
            assert_eq!(request["model"], "fixture");
            assert!(request["cache_key"].is_null());
            let headers = &request["headers"];
            let key = expected["key"].as_str().unwrap();
            if api == "anthropic-messages" {
                assert_eq!(headers["x-api-key"], key);
            } else {
                assert_eq!(headers["authorization"], format!("Bearer {key}"));
            }
            assert_eq!(headers["x-configured-provider"], expected["provider"]);
            assert_eq!(headers["x-configured-model"], expected["model"]);
            assert_eq!(headers["x-configured-literal"], "UPPERCASE_LITERAL");
            assert_eq!(
                headers["x-configured-escape"],
                "$OPI_CONFIGURED_PROVIDER/!literal/$1/${bad-name}"
            );
            if row["transform"] == true {
                assert!(headers.get("x-configured-drop").is_none());
                assert!(headers.get("x-configured-remove").is_none());
                assert_eq!(headers["x-configured-shared"], "call");
                assert_eq!(headers["x-configured-transformed"], "yes");
                assert_eq!(callbacks.len(), 2);
                assert_eq!(callbacks[0]["transform"]["X-Configured-Shared"], "call");
                assert_eq!(
                    callbacks[0]["transform"]["x-configured-remove"],
                    Value::Null
                );
                assert_eq!(callbacks[1], "payload");
            } else {
                assert_eq!(headers["x-configured-shared"], expected["model"]);
            }
        }
        rust.push(json!({"id": row["id"], "success": success, "providerAuth": provider, "modelAuth": model, "callbacks": callbacks}));
    }
    let requests = server.received_requests().await.unwrap();
    let rust = json!({"calls": rust, "wire": peer_headers(&requests)});
    if let Some(pi) = pi_observations(root.path(), &origin, api, "headers").await {
        let after = server.received_requests().await.unwrap();
        let pi = json!({"calls": pi["calls"], "wire": peer_headers(&after[requests.len()..])});
        println!(
            "CONFIGURED_AUTH_PAIR {}",
            json!({"api": api, "rust": rust, "pi": pi})
        );
        assert_eq!(rust, pi, "{api}");
    }
}
