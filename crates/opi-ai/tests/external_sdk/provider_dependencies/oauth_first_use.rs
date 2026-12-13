use base64::Engine as _;
use opi_ai::auth::oauth::anthropic::{ANTHROPIC_CLIENT_ID, AnthropicOAuthProvider};
use opi_ai::auth::oauth::chatgpt::OpenAiChatGptOAuthProvider;
use opi_ai::auth::oauth::codex::{CODEX_CLIENT_ID, CodexOAuthProvider};
use opi_ai::auth::oauth::copilot::{CopilotUrls, GitHubCopilotOAuthProvider};
use opi_ai::auth::oauth::kimi_coding::{KIMI_CLIENT_ID, KimiCodingOAuthProvider};
use opi_ai::auth::oauth::meta::MetaOAuthProvider;
use opi_ai::auth::oauth::no_redirect_client;
use opi_ai::auth::oauth::openrouter::OpenRouterOAuthProvider;
use opi_ai::auth::oauth::xai::{XAI_CLIENT_ID, XaiOAuthProvider};
use opi_ai::auth::{LoginPresenter, OAuthCredential, OAuthLoginMethod, OAuthProvider};
use opi_ai::credential::{Credential, CredentialStore};
use opi_ai::mutation::{InMemoryCredentialStore, write_mutation};
use opi_ai::test_support::MockProvider;
use secrecy::ExposeSecret;
use time::OffsetDateTime;
use wiremock::matchers::path;

use super::*;

const WAIT: Duration = Duration::from_secs(8);
const CANARY: &str = "fixture-sensitive-error-detail";
const OLD: &str = "fixture-old-access";
const REFRESH: &str = "fixture-old-refresh";
const COPILOT: &str = "tid=1;proxy-ep=proxy.individual.githubcopilot.com";
const ISSUED: &str = "fixture-issued-client";
const DEVICE_ID: &str = "11111111-2222-4333-8444-555555555555";
const ACCOUNT: &str = "fixture-account";
const CASES: [(&str, usize); 8] = [
    ("anthropic", 1),
    ("openai", 1),
    ("openai-codex", 1),
    ("github-copilot", 2),
    ("openrouter", 0),
    ("kimi-coding", 1),
    ("meta", 1),
    ("xai", 2),
];
const WIRE: [(&str, &str); 9] = [
    ("POST", "/v1/oauth/token"),
    ("POST", "/api/accounts/oauth/token"),
    ("POST", "/oauth/token"),
    ("GET", "/copilot_internal/v2/token"),
    ("GET", "/models"),
    ("POST", "/api/oauth/token"),
    ("POST", "/muse-code/key"),
    ("POST", "/oauth2/token"),
    ("POST", "/oauth2/token"),
];

async fn mount(peer: &MockServer) {
    let xai_tries = AtomicUsize::new(0);
    for (verb, route) in &WIRE[..7] {
        Mock::given(method(*verb))
            .and(path(*route))
            .respond_with(|request: &wiremock::Request| match request.url.path() {
                "/copilot_internal/v2/token" => ResponseTemplate::new(200).set_body_json(json!({
                    "token": COPILOT, "expires_at": 4102444800_u64,
                })),
                "/models" => ResponseTemplate::new(200).set_body_json(json!({"data": []})),
                "/muse-code/key" => ResponseTemplate::new(200).set_body_json(json!({"api_key": "fixture-meta"})),
                _ => {
                    let mut body = json!({
                        "access_token": "fixture-rotated-access", "refresh_token": "fixture-new-refresh",
                        "expires_in": 3600, "scope": "chatgpt.tokens.use.direct",
                    });
                    if request.url.path() == "/oauth/token" {
                        let payload = json!({"https://api.openai.com/auth": {"chatgpt_account_id": ACCOUNT}});
                        let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload.to_string());
                        body["access_token"] = json!(format!("eyJhbGciOiJSUzI1NiJ9.{claims}.fixture"));
                    }
                    ResponseTemplate::new(200).set_body_json(body)
                }
            })
            .mount(peer)
            .await;
    }
    Mock::given(method("POST"))
        .and(path("/oauth2/token"))
        .respond_with(move |_: &wiremock::Request| {
            if xai_tries.fetch_add(1, Ordering::SeqCst) == 0 {
                ResponseTemplate::new(400).set_body_json(json!({
                    "error": "server_error", "error_description": CANARY,
                }))
            } else {
                ResponseTemplate::new(200).set_body_json(json!({
                    "access_token": "fixture-rotated-access", "refresh_token": "fixture-new-refresh", "expires_in": 3600,
                }))
            }
        })
        .with_priority(1)
        .mount(peer)
        .await;
}

fn offline_flows(origin: &str) -> Vec<Arc<dyn OAuthProvider>> {
    let url = |path| format!("{origin}{path}");
    let copilot_urls = CopilotUrls {
        device_code_url: url("/login/device/code"),
        access_token_url: url("/login/oauth/access_token"),
        copilot_token_url: url("/copilot_internal/v2/token"),
    };
    let default_urls = copilot_urls.clone();
    let models_origin = origin.to_owned();
    let authorize = url("/fixture/authorize");
    vec![
        Arc::new(AnthropicOAuthProvider::new(
            authorize.clone(),
            url("/v1/oauth/token"),
            ANTHROPIC_CLIENT_ID.into(),
            WAIT,
        )),
        Arc::new(OpenAiChatGptOAuthProvider::new_with_endpoints(
            authorize.clone(),
            url("/api/accounts/oauth/token"),
            None,
            Some(DEVICE_ID.into()),
            WAIT,
        )),
        Arc::new(CodexOAuthProvider::new(
            authorize.clone(),
            url("/oauth/token"),
            CODEX_CLIENT_ID.into(),
            WAIT,
        )),
        Arc::new(GitHubCopilotOAuthProvider::new_with_endpoints(
            copilot_urls,
            Arc::new(move |_| default_urls.clone()),
            Arc::new(move |token, _| {
                assert!(token == COPILOT);
                models_origin.clone()
            }),
            Vec::new(),
            WAIT,
            no_redirect_client(),
        )),
        Arc::new(OpenRouterOAuthProvider::new(
            authorize,
            url("/api/v1/auth/keys"),
            WAIT,
        )),
        Arc::new(KimiCodingOAuthProvider::new_with_oauth_host(origin)),
        Arc::new(MetaOAuthProvider::new_with_endpoints(
            origin,
            url("/muse-code/key"),
        )),
        Arc::new(XaiOAuthProvider::new_with_endpoints(
            url("/oauth2/device/code"),
            url("/oauth2/token"),
        )),
    ]
}

#[derive(Default)]
struct PreCancelledPresenter {
    prompts: AtomicUsize,
    notices: AtomicUsize,
}

impl LoginPresenter for PreCancelledPresenter {
    fn await_login_cancelled(&self) -> BoxAuthFuture<'_, Result<(), ProviderError>> {
        Box::pin(async { Ok(()) })
    }

    fn select_login_method<'a>(
        &'a self,
        _: &'a str,
        _: &'a [OAuthLoginMethod],
        default: OAuthLoginMethod,
    ) -> BoxAuthFuture<'a, Result<OAuthLoginMethod, ProviderError>> {
        self.prompts.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move { Ok(default) })
    }

    fn prompt_text<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
    ) -> BoxAuthFuture<'a, Result<String, ProviderError>> {
        self.prompts.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(String::new()) })
    }

    fn await_manual_code(&self) -> BoxAuthFuture<'_, Result<String, ProviderError>> {
        self.prompts.fetch_add(1, Ordering::SeqCst);
        Box::pin(std::future::pending())
    }

    fn present_auth_url<'a>(&'a self, _: &'a str) -> BoxAuthFuture<'a, Result<(), ProviderError>> {
        self.notices.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(()) })
    }

    fn present_device_code<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
    ) -> BoxAuthFuture<'a, Result<(), ProviderError>> {
        self.notices.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(()) })
    }

    fn notify_progress(&self, _: &str) {
        self.notices.fetch_add(1, Ordering::SeqCst);
    }

    fn notify_success(&self) {
        panic!("cancelled login reported success");
    }

    fn notify_failure(&self, reason: &str) {
        assert!(!reason.contains(CANARY));
    }
}

async fn rust_use(peer: &MockServer) -> Value {
    let store = Arc::new(InMemoryCredentialStore::new());
    let mut models = Models::new();
    models.set_credential_store(store.clone());
    for (flow, (id, _)) in offline_flows(&peer.uri()).into_iter().zip(CASES) {
        assert_eq!(
            flow.id(),
            if id == "openai" { "openai-chatgpt" } else { id }
        );
        assert!(!flow.name().is_empty());
        models
            .register_oauth_route(
                Box::new(MockProvider::new_with_models(id, vec![], vec![])),
                flow,
                Default::default(),
            )
            .unwrap();
    }
    let mut cancelled = Vec::new();
    for (provider, _) in CASES {
        assert!(models.check_auth(provider).await.unwrap().is_none());
        assert!(
            models
                .get_auth(provider, Default::default())
                .await
                .unwrap()
                .is_none()
        );
        let presenter = PreCancelledPresenter::default();
        let login = tokio::time::timeout(WAIT, models.login(provider, &presenter))
            .await
            .unwrap();
        let stop = match login {
            Err(opi_ai::ModelsError::AuthResolution { error, .. })
                if matches!(*error, ProviderError::LoginCancelled { .. }) =>
            {
                "aborted"
            }
            _ => "unexpected",
        };
        assert!(store.read(provider).await.unwrap().is_none());
        cancelled.push(json!({"provider": provider, "stop": stop,
            "prompts": presenter.prompts.load(Ordering::SeqCst), "notices": presenter.notices.load(Ordering::SeqCst),
        }));
    }
    assert!(peer.received_requests().await.unwrap().is_empty());

    let mut first_use = Vec::new();
    for (provider, expected_sends) in CASES {
        let before = peer.received_requests().await.unwrap().len();
        let retained = provider == "openrouter";
        let expiry = if retained {
            time::Duration::hours(1)
        } else {
            time::Duration::minutes(-10)
        };
        let credential = OAuthCredential {
            access: OLD.into(),
            refresh: REFRESH.into(),
            expires_at: Some(OffsetDateTime::now_utc() + expiry),
            base_url: None,
            account_id: None,
            client_id: (provider == "openai").then(|| ISSUED.to_owned()),
            enterprise_domain: None,
            available_model_ids: None,
            available_classifier_model_ids: None,
            scopes: None,
        };
        store
            .modify(provider, write_mutation(credential.into()))
            .await
            .unwrap();
        assert_eq!(
            models.check_auth(provider).await.unwrap().unwrap().kind,
            opi_ai::AuthCheckKind::OAuth
        );
        assert_eq!(peer.received_requests().await.unwrap().len(), before);
        let failure = if provider == "xai" {
            let error = models
                .get_auth(provider, Default::default())
                .await
                .unwrap_err();
            assert!(
                matches!(&error, opi_ai::ModelsError::AuthResolution { error, .. } if matches!(**error, ProviderError::AuthFailed(_)))
            );
            let Some(Credential::OAuthToken {
                access, refresh, ..
            }) = store.read(provider).await.unwrap()
            else {
                panic!("refresh failure lost credential");
            };
            assert!(access.expose_secret() == OLD && refresh.expose_secret() == REFRESH);
            json!({"retained": true, "body_detail": format!("{error:?} {error}").contains(CANARY)})
        } else {
            Value::Null
        };
        let first = models
            .get_auth(provider, Default::default())
            .await
            .unwrap()
            .unwrap();
        let Some(Credential::OAuthToken {
            access, account_id, ..
        }) = store.read(provider).await.unwrap()
        else {
            panic!("first use lost credential");
        };
        assert!(first.secret.expose_secret() == access.expose_secret());
        assert_eq!(access.expose_secret() == OLD, retained);
        assert!(matches!(
            first.provenance.source,
            AuthProvenanceSource::OAuth { .. }
        ));
        assert_eq!(first.scheme, AuthScheme::Bearer);
        assert_eq!(
            peer.received_requests().await.unwrap().len() - before,
            expected_sends
        );
        let reused = models
            .get_auth(provider, Default::default())
            .await
            .unwrap()
            .unwrap();
        assert!(reused.secret.expose_secret() == first.secret.expose_secret());
        assert_eq!(
            peer.received_requests().await.unwrap().len() - before,
            expected_sends
        );
        let special = match provider {
            "github-copilot" => first.base_url,
            "openai-codex" => account_id,
            _ => None,
        };
        first_use.push(
            json!({"provider": provider, "stored": if retained {"reused"} else {"rotated"},
            "sends": expected_sends, "failure": failure, "special": special}),
        );
    }
    json!({"cancelled": cancelled, "first_use": first_use})
}

async fn wire(peer: &MockServer) -> Vec<Value> {
    peer.received_requests().await.unwrap().iter().map(|request| {
        let route = request.url.path();
        let header = |name| request.headers.get(name).and_then(|value| value.to_str().ok()).unwrap_or_default();
        let client = match route {
            "/v1/oauth/token" => ANTHROPIC_CLIENT_ID, "/api/accounts/oauth/token" => ISSUED,
            "/oauth/token" => CODEX_CLIENT_ID, "/api/oauth/token" => KIMI_CLIENT_ID, "/oauth2/token" => XAI_CLIENT_ID,
            _ => "",
        };
        let grant = [ ("client_id", client), ("grant_type", "refresh_token"), ("refresh_token", REFRESH) ];
        let valid = match route {
            "/copilot_internal/v2/token" => header("authorization") == format!("Bearer {REFRESH}") && request.body.is_empty(),
            "/models" => header("authorization") == format!("Bearer {COPILOT}") && request.body.is_empty(),
            "/muse-code/key" => header("authorization") == format!("Bearer {REFRESH}") && request.body == b"{}",
            "/v1/oauth/token" => {
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                header("content-type").starts_with("application/json") && grant.iter().all(|(key, value)| body[*key] == *value)
            }
            _ => {
                let body = url::form_urlencoded::parse(&request.body).collect::<std::collections::BTreeMap<_, _>>();
                header("content-type").starts_with("application/x-www-form-urlencoded") &&
                    grant.iter().all(|(key, value)| body.get(*key).is_some_and(|observed| observed == value)) &&
                    (route != "/api/accounts/oauth/token" || body.get("resource").is_some_and(|value| value == "https://api.openai.com/v1"))
            }
        };
        json!({"method": request.method.as_str(), "path": route, "valid": valid && request.url.query().is_none()})
    }).collect()
}

fn pi_use(snapshot: PathBuf, peer: &str) -> Value {
    let output = pi_observer("observe_oauth_first_use.mjs")
        .arg(snapshot)
        .arg(peer)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("decode Pi OAuth trace")
}

#[tokio::test]
async fn oauth_registration_pre_cancel_first_use_and_reuse() {
    let peer = loopback_peer().await;
    mount(&peer).await;
    let rust = rust_use(&peer).await;
    let rust_wire = wire(&peer).await;
    let pi = if let Some(snapshot) = std::env::var_os("OPI_PI_OAUTH_FIRST_USE") {
        peer.reset().await;
        mount(&peer).await;
        let origin = peer.uri();
        Some(
            tokio::task::spawn_blocking(move || pi_use(snapshot.into(), &origin))
                .await
                .unwrap(),
        )
    } else {
        None
    };
    let pi_wire = if pi.is_some() {
        wire(&peer).await
    } else {
        Vec::new()
    };
    println!(
        "OAUTH_FIRST_USE_PAIR {}",
        json!({"rust": rust, "pi": pi, "rust_wire": rust_wire, "pi_wire": pi_wire})
    );
    let expected: Vec<_> = WIRE
        .iter()
        .map(|(method, path)| json!({"method": method, "path": path, "valid": true}))
        .collect();
    assert_eq!(rust_wire, expected);
    assert_eq!(rust["first_use"][7]["failure"]["body_detail"], false);
    if let Some(mut pi) = pi {
        assert_eq!(pi_wire, expected);
        assert_eq!(pi["first_use"][7]["failure"]["body_detail"], true);
        pi["first_use"][7]["failure"]["body_detail"] = json!(false);
        assert_eq!(rust["first_use"], pi["first_use"]);
        assert_eq!(rust["cancelled"], pi["cancelled"]);
    }
    assert_eq!(
        rust["cancelled"],
        json!(
            CASES
                .iter()
                .map(|(provider, _)| json!({
                    "provider": provider, "stop": "aborted", "prompts": 0, "notices": 0,
                }))
                .collect::<Vec<_>>()
        )
    );
}
