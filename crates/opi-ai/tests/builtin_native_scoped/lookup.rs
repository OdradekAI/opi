use super::{context, request};
use opi_ai::auth::{AuthEnv, ResolvedChatAuth};
use opi_ai::credential::{BoxAuthFuture, CredentialSource, CredentialStoreError};
use opi_ai::message::{AssistantContent, InputContent, Message, UserMessage};
use opi_ai::stream::StopReason;
use opi_ai::{AuthScheme, ChatAuthOptions, ModelsError};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio_util::sync::CancellationToken;
use wiremock::Request as WireRequest;
use wiremock::matchers::path_regex;

use super::{
    ApiKeyCredential, Arc, BuiltinOverrides, ChatModelRecord, Credential, CredentialStore,
    ExposeSecret, HttpClient, Mock, MockServer, Models, ResponseTemplate, SecretString,
    register_builtin,
};

#[path = "../support/bedrock_frames.rs"]
mod bedrock_frames;

const FIXTURE: &str = include_str!("../data/pi-1.6.1-cloud-lookup.json");
const BEDROCK: &str = "amazon-bedrock";
const BEDROCK_MODEL: &str = "us.anthropic.claude-opus-4-8";
const VERTEX_MODEL: &str = "gemini-2.5-flash";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Case {
    id: String,
    provider: String,
    stored_key: Option<String>,
    #[serde(default)]
    stored_env: BTreeMap<String, String>,
    #[serde(default)]
    store_unavailable: bool,
    api_key: Option<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    ambient: BTreeMap<String, String>,
    #[serde(default)]
    cancelled: bool,
    #[serde(default)]
    adc: bool,
    #[serde(default)]
    forbidden: bool,
    lookup: String,
    key: Option<String>,
    resolved_key: Option<String>,
    reads: usize,
    result: String,
    model_auth: Option<String>,
    session: Option<String>,
    vertex_endpoint: Option<VertexEndpoint>,
}

#[derive(Deserialize)]
struct VertexEndpoint {
    dedicated: Option<String>,
    generic: Option<String>,
    prefix: String,
}

impl Case {
    fn vertex_collection(&self) -> String {
        let prefix = self
            .vertex_endpoint
            .as_ref()
            .map_or("v1", |endpoint| &endpoint.prefix);
        format!("{prefix}/publishers/google/models")
    }
}

struct CountingStore {
    credential: Option<Credential>,
    unavailable: bool,
    reads: AtomicUsize,
}

impl CredentialStore for CountingStore {
    fn read<'a>(
        &'a self,
        provider: &'a str,
    ) -> BoxAuthFuture<'a, Result<Option<Credential>, CredentialStoreError>> {
        Box::pin(async move {
            self.reads.fetch_add(1, Ordering::SeqCst);
            if self.unavailable {
                return Err(CredentialStoreError::BackendUnavailable {
                    provider: provider.to_owned(),
                    reason: "fixture store unavailable".into(),
                });
            }
            Ok(self.credential.clone())
        })
    }

    fn write<'a>(
        &'a self,
        _: &'a str,
        _: &'a Credential,
    ) -> BoxAuthFuture<'a, Result<(), CredentialStoreError>> {
        panic!("lookup must not write this store")
    }

    fn delete<'a>(&'a self, _: &'a str) -> BoxAuthFuture<'a, Result<(), CredentialStoreError>> {
        panic!("lookup must not delete from this store")
    }

    fn probe<'a>(&'a self, _: &'a str) -> BoxAuthFuture<'a, CredentialSource> {
        panic!("lookup must not probe this store")
    }
}

fn auth_env(env: &BTreeMap<String, String>) -> AuthEnv {
    env.iter()
        .map(|(name, value)| (name.clone(), value.as_str().into()))
        .collect()
}

struct CaseFiles {
    adc: PathBuf,
    missing: PathBuf,
}

impl CaseFiles {
    fn expand(&self, mut env: BTreeMap<String, String>) -> BTreeMap<String, String> {
        for value in env.values_mut() {
            match value.as_str() {
                "@adc" => *value = self.adc.to_str().unwrap().to_owned(),
                "@missing" => *value = self.missing.to_str().unwrap().to_owned(),
                _ => {}
            }
        }
        env
    }
}

fn observe_query(
    result: Result<Option<ResolvedChatAuth>, ModelsError>,
    vertex_base: Option<&str>,
) -> Value {
    match result {
        Ok(Some(resolved)) => {
            let key = match resolved.auth().scheme {
                AuthScheme::Bearer | AuthScheme::ApiKey => {
                    Some(resolved.auth().secret.expose_secret())
                }
                _ => None,
            };
            let header = resolved
                .headers()
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("x-fixture-model"))
                .and_then(|(_, value)| value.as_deref());
            let mut observed = json!({"status": "ready", "key": key, "header": header});
            if let Some(base) = vertex_base {
                let endpoint = resolved.auth().base_url.as_deref().unwrap_or_default();
                observed["endpoint"] =
                    json!(endpoint.strip_prefix(base).unwrap_or("outside fixture"));
            }
            observed
        }
        Ok(None) => json!({"status": "missing"}),
        Err(ModelsError::CallCancelled) => json!({"status": "cancelled"}),
        Err(_) => json!({"status": "error"}),
    }
}

async fn observe_rust(
    case: &Case,
    files: &CaseFiles,
    server: &MockServer,
    isolation: &BTreeMap<String, String>,
) -> Value {
    let stored_env = files.expand(case.stored_env.clone());
    let credential = (case.stored_key.is_some() || !stored_env.is_empty()).then(|| {
        Credential::ApiKey(ApiKeyCredential::new(
            case.stored_key.as_deref().map(Into::into),
            auth_env(&stored_env),
        ))
    });
    let store = Arc::new(CountingStore {
        credential,
        unavailable: case.store_unavailable,
        reads: AtomicUsize::new(0),
    });
    let mut ambient = isolation.clone();
    ambient.extend(files.expand(case.ambient.clone()));
    let ambient = ambient
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect::<Vec<_>>();
    let mut models = Models::new();
    models.set_credential_store(store.clone());
    let base = format!("{}/{}", server.uri(), case.id);
    let mut overrides = BuiltinOverrides::default();
    let vertex_base = if case.provider == BEDROCK {
        overrides.aws_auth.base_url = Some(base.clone());
        None
    } else {
        if let Some(endpoint) = &case.vertex_endpoint {
            overrides.vertex_auth.base_url = endpoint
                .dedicated
                .as_deref()
                .map(|suffix| format!("{base}{suffix}"));
            if let Some(suffix) = &endpoint.generic {
                overrides
                    .base_urls
                    .insert(case.provider.clone(), format!("{base}{suffix}"));
            }
        } else {
            overrides.vertex_auth.base_url = Some(base.clone());
        }
        Some(base.as_str())
    };
    register_builtin(
        &mut models,
        context(&ambient),
        Arc::new(HttpClient::new()),
        &overrides,
    )
    .unwrap();
    let model_id = if case.provider == BEDROCK {
        BEDROCK_MODEL
    } else {
        VERTEX_MODEL
    };
    let mut model = models.get_model(&case.provider, model_id).unwrap();
    model
        .headers
        .push(("x-fixture-model".into(), Some("lookup-model".into())));
    let env = auth_env(&files.expand(case.env.clone()));
    let api_key = case.api_key.as_deref().map(SecretString::from);
    let cancel = CancellationToken::new();
    if case.cancelled {
        cancel.cancel();
    }
    let options = ChatAuthOptions {
        env: &env,
        api_key: api_key.as_ref(),
        min_oauth_validity: None,
    };
    let begin = server.received_requests().await.unwrap().len();
    let provider = observe_query(
        models
            .get_chat_auth_with_options(&case.provider, None, options, &cancel)
            .await,
        vertex_base,
    );
    let provider_reads = store.reads.load(Ordering::SeqCst);
    let model_lookup = observe_query(
        models
            .get_chat_auth_with_options(&case.provider, Some(&model), options, &cancel)
            .await,
        vertex_base,
    );
    let query_reads = store.reads.load(Ordering::SeqCst);
    let lookup_end = server.received_requests().await.unwrap().len();
    let mut request = request().with_auth_env(env);
    request.model = format!("{}:{model_id}", case.provider);
    request.cancel = cancel;
    request.context = opi_ai::transcript::normalize_context(opi_ai::transcript::Context {
        messages: vec![Message::User(UserMessage {
            content: vec![InputContent::Text {
                text: "fixture user".into(),
            }],
            timestamp_ms: 0,
        })],
        ..Default::default()
    })
    .unwrap();
    if let Some(key) = api_key {
        request = request.with_auth_api_key(key);
    }
    let result = models
        .complete_simple(
            ChatModelRecord::new(&case.provider, model),
            request,
            Default::default(),
        )
        .await;
    let result = match result {
        Ok(message) => {
            if message.stop_reason == StopReason::Stop && message.content.iter().any(|item| {
                matches!(item, AssistantContent::Text { text, .. } if text == "cloud lookup ok")
            }) { "text" } else { "unexpected" }
        }
        Err(error) => {
            let diagnostic = error.cause().to_string();
            if let Some(key) = case.api_key.as_ref().filter(|value| !value.is_empty()) {
                assert!(!diagnostic.contains(key), "credential in diagnostic, {}", case.id);
            }
            if error.message().stop_reason == StopReason::Aborted { "cancelled" } else { "error" }
        }
    };
    let requests = server.received_requests().await.unwrap();
    json!({
        "queries": [provider, model_lookup],
        "reads": [provider_reads, query_reads - provider_reads, store.reads.load(Ordering::SeqCst) - query_reads],
        "result": result,
        "lookupWire": observe_wire(&requests[begin..lookup_end]),
        "callWire": observe_wire(&requests[lookup_end..]),
    })
}

fn observe_wire(requests: &[WireRequest]) -> Vec<Value> {
    requests.iter().map(|request| {
        let path = request.url.path().split_once('/').unwrap().1.split_once('/').unwrap().1;
        let header = |name| request.headers.get(name).map(|value| value.to_str().unwrap());
        let mut auth = header("authorization").map(str::to_owned);
        if let Some(scope) = auth.as_deref().and_then(|auth| auth.strip_prefix("AWS4-HMAC-SHA256 Credential=")) {
            let parts = scope.split('/').collect::<Vec<_>>();
            assert_eq!(parts[3], "bedrock");
            auth = Some(format!("SigV4 {}@{}", parts[0], parts[2]));
        }
        if let Some(key) = header("x-goog-api-key") {
            assert!(auth.is_none(), "API key and bearer must be mutually exclusive");
            auth = Some(format!("API key {key}"));
        }
        let mut trace = json!({"method": request.method.as_str(), "path": path, "auth": auth, "session": header("x-amz-security-token")});
        if path.ends_with(":streamGenerateContent") {
            trace["query"] = json!(request.url.query());
        }
        if path == "sts" {
            let fields = url::form_urlencoded::parse(&request.body).collect::<BTreeMap<_, _>>();
            trace["exchange"] = json!({
                "grant": fields.get("grant_type"),
                "subject": fields.get("subject_token"),
                "audience": fields.get("audience"),
            });
        }
        trace
    }).collect()
}

fn expected_queries(case: &Case, key: Option<&str>, pi: bool) -> Vec<Value> {
    [None, Some("lookup-model")]
        .into_iter()
        .map(|header| {
            if case.lookup == "ready" {
                let mut query = json!({"status": "ready", "key": key, "header": header});
                if !pi && case.provider != BEDROCK {
                    query["endpoint"] = json!(format!("/{}", case.vertex_collection()));
                }
                query
            } else {
                json!({"status": case.lookup})
            }
        })
        .collect()
}

const AUDIENCE: &str = "//iam.googleapis.com/projects/1234/locations/global/workloadIdentityPools/fixture/providers/demo";

fn credential_wire() -> Vec<Value> {
    vec![
        json!({"method": "GET", "path": "subject", "auth": null, "session": null}),
        json!({"method": "POST", "path": "sts", "auth": null, "session": null, "exchange": {
            "grant": "urn:ietf:params:oauth:grant-type:token-exchange",
            "subject": "fixture-subject-token", "audience": AUDIENCE,
        }}),
    ]
}

fn expected(case: &Case, pi: bool) -> Value {
    let adc_wire = if case.adc {
        credential_wire()
    } else {
        Vec::new()
    };
    let lookups = if pi {
        Vec::new()
    } else {
        [adc_wire.clone(), adc_wire.clone()].concat()
    };
    let mut call_wire = adc_wire;
    if let Some(auth) = &case.model_auth {
        let path = if case.provider == BEDROCK {
            format!("model/{BEDROCK_MODEL}/converse-stream")
        } else {
            format!(
                "{}/{VERTEX_MODEL}:streamGenerateContent",
                case.vertex_collection()
            )
        };
        let mut request =
            json!({"method": "POST", "path": path, "auth": auth, "session": case.session});
        if case.provider != BEDROCK {
            request["query"] = json!("alt=sse");
        }
        call_wire.push(request);
    }
    let key = case.key.as_deref();
    let reads = [case.reads; 3];
    json!({
        "queries": expected_queries(case, if pi { key } else { case.resolved_key.as_deref().or(key) }, pi),
        "reads": reads,
        "result": case.result,
        "lookupWire": lookups,
        "callWire": call_wire,
    })
}

fn pi_output(snapshot: &Path, inputs: &Path, peer: &str) -> Value {
    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let script = crate_dir.join(
        "../../scripts/pi-sdk-conformance/differential/tools/catalog/observe_cloud_lookup.mjs",
    );
    let fixture = crate_dir.join("tests/data/pi-1.6.1-cloud-lookup.json");
    let mut command = Command::new("node");
    command
        .arg(script)
        .arg(snapshot)
        .arg(fixture)
        .arg(inputs)
        .arg(peer)
        .env_clear();
    for name in ["PATH", "SystemRoot", "WINDIR", "TMP", "TEMP", "TMPDIR"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    let output = command.output().expect("run pinned Pi observer");
    assert!(
        output.status.success(),
        "Pi observer: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("one Pi trace object")
}

#[tokio::test]
async fn builtin_cloud_options_select_auth_before_lookup_and_dispatch() {
    let cases: Vec<Case> = serde_json::from_str(FIXTURE).unwrap();
    let server = MockServer::start().await;
    let mut bedrock_stream = Vec::new();
    for (event, payload) in [
        ("messageStart", r#"{"role":"assistant"}"#),
        (
            "contentBlockDelta",
            r#"{"contentBlockIndex":0,"delta":{"text":"cloud lookup ok"}}"#,
        ),
        ("contentBlockStop", r#"{"contentBlockIndex":0}"#),
        ("messageStop", r#"{"stopReason":"end_turn"}"#),
        (
            "metadata",
            r#"{"usage":{"inputTokens":1,"outputTokens":1,"totalTokens":2}}"#,
        ),
    ] {
        bedrock_frames::frame(
            &mut bedrock_stream,
            &[
                (":message-type", "event"),
                (":event-type", event),
                (":content-type", "application/json"),
            ],
            serde_json::from_str(payload).unwrap(),
        );
    }
    for case in &cases {
        let generation = if case.forbidden {
            ResponseTemplate::new(403)
                .set_body_json(json!({"message": "fixture authorization denied"}))
        } else if case.provider == BEDROCK {
            ResponseTemplate::new(200)
                .set_body_raw(bedrock_stream.clone(), "application/vnd.amazon.eventstream")
        } else {
            ResponseTemplate::new(200).insert_header("content-type", "text/event-stream").set_body_string(
                "data: {\"candidates\":[{\"index\":0,\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"cloud lookup ok\"}]},\"finishReason\":\"STOP\"}]}\n\n",
            )
        };
        let prefix = &case.id;
        Mock::given(path_regex(format!(
            "^/{prefix}/.*(converse-stream|:streamGenerateContent)$"
        )))
        .respond_with(generation)
        .mount(&server)
        .await;
        Mock::given(super::path(format!("/{prefix}/lookup-complete")))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        if case.adc {
            Mock::given(super::path(format!("/{prefix}/subject")))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(json!({"token": "fixture-subject-token"})),
                )
                .mount(&server)
                .await;
            Mock::given(super::path(format!("/{prefix}/sts")))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "access_token": "fixture-sts-token", "expires_in": 3600, "token_type": "Bearer",
                    "issued_token_type": "urn:ietf:params:oauth:token-type:access_token",
                })))
                .mount(&server)
                .await;
        }
    }
    let files = tempfile::tempdir().unwrap();
    let missing = files.path().join("never-exists");
    let isolation = BTreeMap::from([
        ("AWS_EC2_METADATA_DISABLED".into(), "true".into()),
        ("AWS_BEDROCK_FORCE_HTTP1".into(), "1".into()),
        ("AWS_MAX_ATTEMPTS".into(), "1".into()),
        ("AWS_RETRY_MODE".into(), "standard".into()),
        ("AWS_REGION".into(), "us-east-1".into()),
        ("AWS_CONFIG_FILE".into(), missing.to_str().unwrap().into()),
        (
            "AWS_SHARED_CREDENTIALS_FILE".into(),
            missing.to_str().unwrap().into(),
        ),
    ]);
    let mut inputs = json!({"awsIsolation": isolation});
    let mut rust = BTreeMap::new();
    for case in &cases {
        let adc = files.path().join(format!("{}-adc.json", case.id));
        let case_files = CaseFiles {
            adc,
            missing: missing.clone(),
        };
        let peer = format!("{}/{}", server.uri(), case.id);
        if case.adc {
            let source = json!({
                "type": "external_account", "audience": AUDIENCE,
                "subject_token_type": "urn:ietf:params:oauth:token-type:jwt",
                "token_url": format!("{peer}/sts"),
                "credential_source": {"url": format!("{peer}/subject"), "format": {"type": "json", "subject_token_field_name": "token"}},
            });
            std::fs::write(&case_files.adc, serde_json::to_vec(&source).unwrap()).unwrap();
        }
        inputs[&case.id] = json!({"adc": case_files.adc, "missing": case_files.missing});
        rust.insert(
            &case.id,
            observe_rust(case, &case_files, &server, &isolation).await,
        );
    }
    let mut pi = if let Some(snapshot) = std::env::var_os("OPI_PI_PROVIDER_SNAPSHOT") {
        let begin = server.received_requests().await.unwrap().len();
        let input_path = files.path().join("inputs.json");
        std::fs::write(&input_path, serde_json::to_vec(&inputs).unwrap()).unwrap();
        let peer = server.uri();
        let mut pi = tokio::task::spawn_blocking(move || {
            pi_output(Path::new(&snapshot), &input_path, &peer)
        })
        .await
        .unwrap();
        let requests = server.received_requests().await.unwrap();
        for case in &cases {
            let prefix = format!("/{}/", case.id);
            let end_marker = format!("{prefix}lookup-complete");
            let mut case_wire = requests[begin..]
                .iter()
                .filter(|request| request.url.path().starts_with(&prefix));
            let lookup_wire: Vec<_> = case_wire
                .by_ref()
                .take_while(|request| request.url.path() != end_marker)
                .cloned()
                .collect();
            let call_wire: Vec<_> = case_wire.cloned().collect();
            pi[&case.id]["lookupWire"] = json!(observe_wire(&lookup_wire));
            pi[&case.id]["callWire"] = json!(observe_wire(&call_wire));
        }
        Some(pi)
    } else {
        None
    };
    let mut differences = Vec::new();
    for case in &cases {
        let rust = &rust[&case.id];
        let pi = pi
            .as_mut()
            .map(|value| value.get_mut(&case.id).unwrap().take());
        println!(
            "CLOUD_LOOKUP_PAIR {}",
            json!({"case": case.id, "rust": rust, "pi": pi})
        );
        if let Some(actual) = pi.as_ref() {
            let expected = expected(case, true);
            if *actual != expected {
                differences.push(format!("Pi {}: expected {expected}, got {actual}", case.id));
            }
        }
        let expected = expected(case, false);
        if *rust != expected {
            differences.push(format!("Rust {}: expected {expected}, got {rust}", case.id));
        }
    }
    assert!(differences.is_empty(), "{}", differences.join("\n"));
}
