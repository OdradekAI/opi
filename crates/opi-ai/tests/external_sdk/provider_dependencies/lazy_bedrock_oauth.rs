use std::sync::atomic::AtomicBool;

use opi_ai::api::SimpleOptions;
use opi_ai::api::bedrock::{BedrockConverseStreamChatApi, BedrockOptions};
use opi_ai::auth::oauth::radius::RadiusOAuthProvider;
use opi_ai::auth::{LoginPresenter, OAuthLoginMethod};
use opi_ai::credential::{Credential, CredentialStore};
use opi_ai::mutation::InMemoryCredentialStore;
use opi_ai::providers::bedrock::BedrockProvider;
use opi_ai::retry::smithy::SmithyRetryConfig;
use opi_ai::test_support::MockProvider;
use secrecy::{ExposeSecret, SecretString};
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{header, path, path_regex};

use super::super::fixtures::user_request;
use super::*;

const WAIT: Duration = Duration::from_secs(12);
const HOLD: Duration = Duration::from_secs(3);
const MODEL: &str = "fixture.model-1";
const BEDROCK_PATH: &str = "/model/fixture.model-1/converse-stream";
const RADIUS: &str = "lazy-radius";
const CANARY: &str = "fixture-sensitive-error-detail";
const LOGIN: (&str, &str) = ("fixture-login", "fixture-refresh");
const ROTATED: (&str, &str) = ("fixture-rotated", "fixture-new-refresh");
const BEDROCK_CASES: &[&str] = &[
    "pre-cancel",
    "first-503",
    "recover",
    "cancel-in-flight",
    "reuse",
    "direct",
];

#[derive(Default)]
pub(super) struct Gate {
    reached: AtomicBool,
    notify: Notify,
}

impl Gate {
    fn hold(&self, response: ResponseTemplate) -> ResponseTemplate {
        self.reached.store(true, Ordering::Release);
        self.notify.notify_one();
        response.set_delay(HOLD)
    }
}

#[derive(Default)]
pub(super) struct Gates {
    pub(super) bedrock: Arc<Gate>,
    pub(super) discovery: Arc<Gate>,
}

async fn mount_reached(peer: &MockServer, label: &str, gate: Arc<Gate>) {
    Mock::given(method("GET"))
        .and(path(format!("/fixture/reached/{label}")))
        .respond_with(move |_: &wiremock::Request| {
            ResponseTemplate::new(if gate.reached.load(Ordering::Acquire) {
                204
            } else {
                404
            })
        })
        .mount(peer)
        .await;
}

pub(super) async fn mount_bedrock(peer: &MockServer) -> Arc<Gate> {
    let gate = Arc::new(Gate::default());
    mount_reached(peer, "bedrock", gate.clone()).await;
    let bedrock_gate = gate.clone();
    Mock::given(method("POST"))
        .and(path(BEDROCK_PATH))
        .and(header("x-fixture-case", "cancel-in-flight"))
        .respond_with(move |_: &wiremock::Request| {
            bedrock_gate.hold(bedrock::stream_response("success"))
        })
        .with_priority(1)
        .mount(peer)
        .await;
    Mock::given(method("POST"))
        .and(path(BEDROCK_PATH))
        .and(header("x-fixture-case", "first-503"))
        .respond_with(
            ResponseTemplate::new(503)
                .insert_header("x-amzn-errortype", "ServiceUnavailableException")
                .insert_header("x-amzn-requestid", "fixture-unavailable")
                .set_body_json(json!({"message": CANARY})),
        )
        .with_priority(1)
        .mount(peer)
        .await;
    Mock::given(method("POST"))
        .and(path(BEDROCK_PATH))
        .respond_with(bedrock::stream_response("success"))
        .mount(peer)
        .await;
    gate
}

pub(super) async fn mount(peer: &MockServer) -> Gates {
    let gates = Gates {
        bedrock: mount_bedrock(peer).await,
        discovery: Arc::new(Gate::default()),
    };
    mount_reached(peer, "discovery", gates.discovery.clone()).await;
    // Accept both locations so the pre-fix candidate can complete the
    // same exchanges. The recorded paths below decide conformance.
    let discoveries = AtomicUsize::new(0);
    let discovery_gate = gates.discovery.clone();
    Mock::given(method("GET"))
        .and(path_regex(r"^(/tenant)?/v1/oauth$"))
        .respond_with(move |_: &wiremock::Request| {
            let rejected = ResponseTemplate::new(401).set_body_string(CANARY);
            if discoveries.fetch_add(1, Ordering::SeqCst) == 0 {
                rejected
            } else {
                discovery_gate.hold(rejected)
            }
        })
        .mount(peer)
        .await;
    Mock::given(method("POST"))
        .and(path_regex(r"^(/tenant)?/v1/oauth/device$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "device_code": "fixture-private-device", "user_code": "OPEN-123",
            "verification_uri": format!("{}/verify", peer.uri()), "expires_in": 60, "interval": 1,
        })))
        .mount(peer)
        .await;
    Mock::given(method("POST"))
        .and(path_regex(r"^(/tenant)?/v1/oauth/token$"))
        .respond_with(|request: &wiremock::Request| {
            let (tokens, expiry) = if form_has(request, "grant_type", "refresh_token") {
                (ROTATED, 3600)
            } else {
                (LOGIN, 120)
            };
            ResponseTemplate::new(200).set_body_json(json!({
                "access_token": tokens.0, "refresh_token": tokens.1, "expires_in": expiry,
            }))
        })
        .mount(peer)
        .await;
    gates
}

fn form_has(request: &wiremock::Request, name: &str, value: &str) -> bool {
    url::form_urlencoded::parse(&request.body).any(|(key, field)| key == name && field == value)
}

pub(super) async fn bedrock_rows(peer: &MockServer, gate: &Gate) -> Vec<Value> {
    let model = ModelInfo::new(
        MODEL,
        MODEL,
        WireApi::BedrockConverseStream,
        ModelCapabilities::new(200_000, 8192).with_streaming(true),
    )
    .with_base_url(peer.uri());
    let provider = BedrockProvider::new(Some(peer.uri()), Arc::new(HttpClient::new()))
        .with_models(vec![model.clone()])
        .with_retry_config(SmithyRetryConfig {
            max_attempts: 1,
            ..Default::default()
        });
    let api = BedrockConverseStreamChatApi::new(Arc::new(provider), model.clone()).unwrap();
    let resolver = Arc::new(StaticAuthResolver::new(
        bedrock::auth(),
        SecretString::from(""),
    ));
    let mut models = Models::new();
    let handle = models
        .register_chat_api(
            Arc::new(api),
            resolver.clone(),
            AuthProvenanceSource::Static,
        )
        .unwrap();
    assert!(peer.received_requests().await.unwrap().is_empty());

    let mut rows = Vec::new();
    let record = ChatModelRecord::new("bedrock", model);
    for &case in BEDROCK_CASES {
        let mut request = user_request(MODEL, "say hello");
        request.cache_retention = CacheRetention::Disabled;
        request.timeout = Some(WAIT);
        request
            .extra_headers
            .push(("x-fixture-case".into(), case.into()));
        let cancel = request.cancel.clone();
        if case == "pre-cancel" {
            cancel.cancel();
        }
        let statuses = Arc::new(Mutex::new(Vec::new()));
        request.callbacks = RequestCallbacks::new().with_async_on_response({
            let statuses = statuses.clone();
            move |status, _headers| {
                let statuses = statuses.clone();
                async move {
                    statuses.lock().unwrap().push(status);
                    Ok(())
                }
            }
        });
        let mut call = match case {
            "direct" => models.stream_direct(
                record.clone(),
                request,
                handle.options(BedrockOptions::default()),
                resolver.resolve().await.unwrap(),
            ),
            "reuse" => models.stream(
                record.clone(),
                request,
                handle.options(BedrockOptions::default()),
            ),
            _ => models.stream_simple(record.clone(), request, SimpleOptions::default()),
        };
        if case == "cancel-in-flight" {
            tokio::time::timeout(WAIT, gate.notify.notified())
                .await
                .unwrap();
            cancel.cancel();
        }
        let (events, stopped, text, body_detail) = tokio::time::timeout(WAIT, async {
            let mut events = Vec::new();
            while let Some(event) = call.next().await {
                events.push(match event {
                    Ok(event) => serde_json::to_value(event).unwrap()["type"].clone(),
                    Err(_) => json!("error"),
                });
            }
            let result = call.result_after_cleanup().await;
            let message = match &result {
                Ok(message) => message,
                Err(error) => error.message(),
            };
            (
                events,
                message.stop_reason,
                message_text(message),
                format!("{result:?}").contains(CANARY),
            )
        })
        .await
        .unwrap();
        rows.push(json!({
            "case": case, "events": events, "stop": stopped, "text": text,
            "statuses": *statuses.lock().unwrap(), "body_detail": body_detail,
        }));
    }
    rows
}

struct Presenter {
    method: OAuthLoginMethod,
    selections: AtomicUsize,
    devices: AtomicUsize,
    cancel: CancellationToken,
}

impl Presenter {
    fn new(method: OAuthLoginMethod) -> Self {
        Self {
            method,
            selections: AtomicUsize::new(0),
            devices: AtomicUsize::new(0),
            cancel: CancellationToken::new(),
        }
    }
}

impl LoginPresenter for Presenter {
    fn select_login_method<'a>(
        &'a self,
        id: &'a str,
        methods: &'a [OAuthLoginMethod],
        default: OAuthLoginMethod,
    ) -> BoxAuthFuture<'a, Result<OAuthLoginMethod, ProviderError>> {
        assert_eq!(id, RADIUS);
        assert_eq!(
            methods,
            [OAuthLoginMethod::Browser, OAuthLoginMethod::DeviceCode]
        );
        assert_eq!(default, OAuthLoginMethod::Browser);
        self.selections.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(self.method) })
    }

    fn present_auth_url<'a>(&'a self, _: &'a str) -> BoxAuthFuture<'a, Result<(), ProviderError>> {
        panic!("fixture discovery never presents a browser URL")
    }

    fn present_device_code<'a>(
        &'a self,
        code: &'a str,
        _verification_uri: &'a str,
    ) -> BoxAuthFuture<'a, Result<(), ProviderError>> {
        assert_eq!(code, "OPEN-123");
        self.devices.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(()) })
    }

    fn await_manual_code(&self) -> BoxAuthFuture<'_, Result<String, ProviderError>> {
        panic!("fixture does not use paste-back")
    }

    fn await_login_cancelled(&self) -> BoxAuthFuture<'_, Result<(), ProviderError>> {
        Box::pin(async {
            self.cancel.cancelled().await;
            Ok(())
        })
    }

    fn notify_success(&self) {}

    fn notify_failure(&self, reason: &str) {
        assert!(!reason.contains(CANARY));
    }
}

async fn stored(store: &InMemoryCredentialStore) -> &'static str {
    match store.read(RADIUS).await.unwrap() {
        None => "empty",
        Some(Credential::OAuthToken {
            access, refresh, ..
        }) => match (access.expose_secret(), refresh.expose_secret()) {
            (access, refresh) if (access, refresh) == LOGIN => "login",
            (access, refresh) if (access, refresh) == ROTATED => "rotated",
            _ => "unexpected",
        },
        _ => "unexpected",
    }
}

pub(super) async fn oauth_rows(peer: &MockServer, gate: &Gate) -> Vec<Value> {
    let before = peer.received_requests().await.unwrap().len();
    let store = Arc::new(InMemoryCredentialStore::new());
    let mut models = Models::new();
    models.set_credential_store(store.clone());
    let flow = RadiusOAuthProvider::new_with_gateway(format!("{}/tenant/", peer.uri()))
        .with_identity(RADIUS, "Fixture Radius");
    models
        .register_oauth_route(
            Box::new(MockProvider::new_with_models(RADIUS, vec![], vec![])),
            Arc::new(flow),
            Default::default(),
        )
        .unwrap();
    assert!(models.check_auth(RADIUS).await.unwrap().is_none());
    assert!(
        models
            .get_auth(RADIUS, Default::default())
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(peer.received_requests().await.unwrap().len(), before);
    assert_eq!(stored(&store).await, "empty");
    let mut rows = Vec::new();
    for (case, method) in [
        ("pre-cancel", OAuthLoginMethod::DeviceCode),
        ("first-discovery-failure", OAuthLoginMethod::Browser),
        ("cancel-discovery", OAuthLoginMethod::Browser),
        ("device-login", OAuthLoginMethod::DeviceCode),
    ] {
        let presenter = Presenter::new(method);
        if case == "pre-cancel" {
            presenter.cancel.cancel();
        }
        let operation = async {
            let login = models.login(RADIUS, &presenter);
            if case == "cancel-discovery" {
                let cancel = async {
                    gate.notify.notified().await;
                    presenter.cancel.cancel();
                };
                let (login, ()) = tokio::join!(login, cancel);
                login
            } else {
                login.await
            }
        };
        let result = tokio::time::timeout(WAIT, operation).await.unwrap();
        let outcome = match &result {
            Ok(credential) if credential.access.expose_secret() == LOGIN.0 => "ok",
            Err(opi_ai::ModelsError::AuthResolution { error, .. }) => match error.as_ref() {
                ProviderError::LoginCancelled { .. } => "aborted",
                ProviderError::AuthFailed(_) => "error",
                _ => "unexpected",
            },
            _ => "unexpected",
        };
        rows.push(json!({
            "case": case, "outcome": outcome, "stored": stored(&store).await,
            "prompts": presenter.selections.load(Ordering::SeqCst), "devices": presenter.devices.load(Ordering::SeqCst),
            "body_detail": format!("{result:?}").contains(CANARY),
        }));
    }
    assert_eq!(
        models.check_auth(RADIUS).await.unwrap().unwrap().kind,
        opi_ai::AuthCheckKind::OAuth
    );
    for case in ["refresh", "reuse"] {
        let auth = models
            .get_auth(RADIUS, Default::default())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(auth.secret.expose_secret(), ROTATED.0);
        assert_eq!(auth.scheme, AuthScheme::Bearer);
        rows.push(json!({
            "case": case, "outcome": "ok", "stored": stored(&store).await,
            "prompts": 0, "devices": 0, "body_detail": false,
        }));
    }
    rows
}

pub(super) async fn wire_rows(peer: &MockServer) -> Vec<Value> {
    peer.received_requests().await.unwrap().iter()
        .filter(|request| !matches!(request.url.path(), "/fixture/reached/bedrock" | "/fixture/reached/discovery" | "/fixture/registered"))
        .map(|request| {
            let route = request.url.path();
            let matches_request = if route == BEDROCK_PATH {
                let auth = request.headers.get("authorization").and_then(|value| value.to_str().ok()).unwrap_or_default();
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                auth.starts_with("AWS4-HMAC-SHA256 Credential=FIXTURESCOPEDKEY/")
                    && auth.contains("/us-west-2/bedrock/aws4_request")
                    && request.headers["x-amz-security-token"] == "fixture-scoped-session"
                    && body["messages"][0]["content"][0]["text"] == "say hello"
            } else if route.ends_with("/token") {
                form_has(request, "client_id", "pi-gateway") && (
                    form_has(request, "grant_type", "refresh_token") && form_has(request, "refresh_token", LOGIN.1)
                    || form_has(request, "grant_type", "urn:ietf:params:oauth:grant-type:device_code")
                        && form_has(request, "device_code", "fixture-private-device")
                )
            } else if route.ends_with("/device") {
                form_has(request, "client_id", "pi-gateway") && form_has(request, "scope", "gateway offline_access")
            } else {
                route.ends_with("/v1/oauth") && request.body.is_empty() && request.headers["accept"] == "application/json"
            };
            json!({
                "method": request.method.as_str(), "path": route,
                "case": request.headers.get("x-fixture-case").and_then(|value| value.to_str().ok()),
                "valid": matches_request, "query": request.url.query(),
                "grant": url::form_urlencoded::parse(&request.body).find_map(|(key, value)| (key == "grant_type").then(|| value.into_owned())),
            })
        }).collect()
}

fn pi_run(snapshot: PathBuf, peer: &str) -> Value {
    let output = pi_observer("observe_lazy_bedrock_oauth.mjs")
        .arg(snapshot)
        .arg(peer)
        .output()
        .expect("run pinned Pi observer");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("decode pinned Pi observation")
}

#[tokio::test]
async fn bedrock_and_oauth_registration_cancel_failure_and_reuse() {
    let peer = loopback_peer().await;
    let gates = mount(&peer).await;
    let rust_bedrock = bedrock_rows(&peer, &gates.bedrock).await;
    let rust_oauth = oauth_rows(&peer, &gates.discovery).await;
    let rust_wire = wire_rows(&peer).await;
    let pi = if let Some(snapshot) = std::env::var_os("OPI_PI_LAZY_REGISTRATION_SNAPSHOT") {
        peer.reset().await;
        mount(&peer).await;
        let origin = peer.uri();
        let upstream = tokio::task::spawn_blocking(move || pi_run(snapshot.into(), &origin))
            .await
            .unwrap();
        Some(upstream)
    } else {
        None
    };
    let pi_wire = if pi.is_some() {
        wire_rows(&peer).await
    } else {
        Vec::new()
    };
    println!(
        "LAZY_REGISTRATION_PAIR {}",
        json!({
            "rust": {"bedrock": rust_bedrock, "oauth": rust_oauth, "wire": rust_wire},
            "pi": pi, "pi_wire": pi_wire,
        })
    );
    assert_eq!(
        rust_wire.len(),
        10,
        "one attempt per model call and exactly five OAuth requests"
    );
    assert!(
        rust_wire
            .iter()
            .all(|row| row["valid"] == true && row["query"].is_null())
    );
    assert!(
        rust_wire[5..]
            .iter()
            .all(|row| row["path"].as_str().unwrap().starts_with("/v1/oauth"))
    );
    assert_eq!(
        rust_oauth
            .iter()
            .map(|row| row["outcome"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["aborted", "error", "aborted", "ok", "ok", "ok"]
    );
    assert_eq!(rust_oauth[0]["prompts"], 0);
    assert_eq!(
        rust_oauth
            .iter()
            .map(|row| row["stored"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["empty", "empty", "empty", "login", "rotated", "rotated"]
    );
    assert!(rust_oauth.iter().all(|row| row["body_detail"] == false));
    if let Some(pi) = pi {
        assert_eq!(rust_wire, pi_wire, "fixture requests on one peer");
        for (rust, up) in [(&rust_bedrock, &pi["bedrock"]), (&rust_oauth, &pi["oauth"])] {
            assert_eq!(
                json!(
                    rust.iter()
                        .map(|row| without_detail(row.clone()))
                        .collect::<Vec<_>>()
                ),
                json!(
                    up.as_array()
                        .unwrap()
                        .iter()
                        .cloned()
                        .map(without_detail)
                        .collect::<Vec<_>>()
                )
            );
        }
    }
    assert_eq!(
        rust_bedrock
            .iter()
            .map(|row| row["stop"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["aborted", "error", "stop", "aborted", "stop", "stop"]
    );
    assert_eq!(
        rust_bedrock
            .iter()
            .map(|row| row["statuses"].clone())
            .collect::<Vec<_>>(),
        [
            json!([]),
            json!([503]),
            json!([200]),
            json!([]),
            json!([200]),
            json!([200]),
        ]
    );
    assert!(rust_bedrock.iter().all(|row| row["body_detail"] == false));
}

fn without_detail(mut row: Value) -> Value {
    row.as_object_mut().unwrap().remove("body_detail");
    row
}
