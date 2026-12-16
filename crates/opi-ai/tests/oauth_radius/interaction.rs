use super::*;
use opi_ai::ModelsError;
use opi_ai::auth::ChatAuthOptions;
use opi_ai::auth::oauth::radius::RADIUS_CALLBACK_HOST;
use std::ffi::OsString;
use std::sync::Mutex;
use tokio_util::sync::CancellationToken;

const PI_SNAPSHOT_ENV: &str = "OPI_PI_RADIUS_INTERACTION";

async fn observe_pi(snapshot: OsString, peer: String, args: &[&str]) -> Value {
    let args = args.iter().map(ToString::to_string).collect::<Vec<_>>();
    tokio::task::spawn_blocking(move || {
        let observer = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(
            "../../scripts/pi-sdk-conformance/differential/tools/auth/observe_radius_interaction.mjs",
        );
        let mut cmd = std::process::Command::new("node");
        cmd.arg(observer)
            .arg(snapshot)
            .arg(peer)
            .args(args)
            .env_clear();
        for name in ["PATH", "SystemRoot", "WINDIR", "TEMP", "TMP", "TMPDIR"] {
            if let Some(value) = std::env::var_os(name) {
                cmd.env(name, value);
            }
        }
        let output = cmd.output().expect("run pinned Pi Radius observer");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).expect("decode Radius observation")
    })
    .await
    .unwrap()
}

struct EndpointPresenter {
    method: OAuthLoginMethod,
    notices: Mutex<Vec<String>>,
}

impl EndpointPresenter {
    fn record<'a>(&self, url: &str) -> BoxAuthFuture<'a, Result<(), ProviderError>> {
        self.notices.lock().unwrap().push(url.to_owned());
        Box::pin(async {
            Err(ProviderError::LoginCancelled {
                provider_id: "radius".into(),
            })
        })
    }
}

impl LoginPresenter for EndpointPresenter {
    fn select_login_method<'a>(
        &'a self,
        _: &'a str,
        methods: &'a [OAuthLoginMethod],
        _: OAuthLoginMethod,
    ) -> BoxAuthFuture<'a, Result<OAuthLoginMethod, ProviderError>> {
        assert!(methods.contains(&self.method));
        Box::pin(async { Ok(self.method) })
    }

    fn present_auth_url<'a>(
        &'a self,
        url: &'a str,
    ) -> BoxAuthFuture<'a, Result<(), ProviderError>> {
        assert_eq!(self.method, OAuthLoginMethod::Browser);
        self.record(url)
    }

    fn present_device_code<'a>(
        &'a self,
        user_code: &'a str,
        verification_uri: &'a str,
    ) -> BoxAuthFuture<'a, Result<(), ProviderError>> {
        assert_eq!(self.method, OAuthLoginMethod::DeviceCode);
        assert_eq!(user_code, "RAD-CODE");
        self.record(verification_uri)
    }

    fn await_manual_code(&self) -> BoxAuthFuture<'_, Result<String, ProviderError>> {
        panic!("Radius has no manual code prompt")
    }

    fn notify_success(&self) {}

    fn notify_failure(&self, _: &str) {}
}

async fn mount_interactive_endpoint(server: &MockServer, browser: bool, endpoint: &str) {
    if browser {
        mount_radius_discovery(server, endpoint).await;
    } else {
        let mut body = radius_device_start(1.into());
        body["verification_uri"] = json!(endpoint);
        mount_radius_device_start(server, body).await;
    }
}

fn browser_query_matches(url: &url::Url) -> bool {
    let pairs: Vec<_> = url.query_pairs().collect();
    let query: std::collections::HashMap<_, _> = pairs
        .iter()
        .map(|(name, value)| (name.as_ref(), value.as_ref()))
        .collect();
    pairs.len() == 8
        && [
            ("response_type", "code"),
            ("client_id", "pi-gateway"),
            ("redirect_uri", "http://127.0.0.1:1456/oauth/callback"),
            ("scope", "gateway offline_access"),
            ("code_challenge_method", "S256"),
            ("handoff", "url"),
        ]
        .into_iter()
        .all(|(name, value)| query.get(name) == Some(&value))
        && query
            .get("code_challenge")
            .is_some_and(|value| value.len() == 43)
        && query.get("state").is_some_and(|value| value.len() >= 16)
}

fn observe_endpoint(browser: bool, notice: Option<&String>) -> Value {
    let normalized = notice.is_some_and(|value| {
        if browser {
            value.starts_with("http://radius.example/a%20b?") && value.ends_with("#help")
        } else {
            value == "https://radius.example/device%20start?lang=en#help"
        }
    });
    let query = (browser && notice.is_some()).then(|| {
        notice
            .and_then(|value| url::Url::parse(value).ok())
            .as_ref()
            .is_some_and(browser_query_matches)
    });
    json!({"presented": notice.is_some(), "normalized": normalized, "pkce_query": query})
}

async fn endpoint_wire(server: &MockServer) -> Vec<Value> {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|request| {
            let valid = match request.url.path() {
                "/v1/oauth" => request.body.is_empty(),
                "/v1/oauth/device" => {
                    let mut form: Vec<_> = url::form_urlencoded::parse(&request.body).collect();
                    form.sort();
                    form == [
                        ("client_id".into(), "pi-gateway".into()),
                        ("scope".into(), "gateway offline_access".into()),
                    ]
                }
                _ => false,
            } && request.url.query().is_none()
                && request.headers["accept"] == "application/json";
            json!({"method": request.method.as_str(), "path": request.url.path(), "valid": valid})
        })
        .collect()
}

#[tokio::test]
async fn radius_validates_and_normalizes_interactive_endpoints() {
    let _guard = radius_port_guard().await;
    let server = radius_browser_peer().await;
    let snapshot = std::env::var_os(PI_SNAPSHOT_ENV);
    let mut rows = Vec::new();
    let mut expected = Vec::new();
    for (mode, normalized_input) in [
        ("browser", "HTTP://Radius.Example:80/a b?legacy=1#help"),
        (
            "device-code",
            "HTTPS://Radius.Example:443/device start?lang=en#help",
        ),
    ] {
        let browser = mode == "browser";
        for (label, endpoint, accepted) in [
            ("non-http", "ftp://radius.example/CANARY", false),
            ("relative", "/CANARY", false),
            ("normalized", normalized_input, true),
        ] {
            server.reset().await;
            mount_interactive_endpoint(&server, browser, endpoint).await;
            let presenter = EndpointPresenter {
                method: if browser {
                    OAuthLoginMethod::Browser
                } else {
                    OAuthLoginMethod::DeviceCode
                },
                notices: Mutex::default(),
            };
            let error = tokio::time::timeout(
                Duration::from_secs(5),
                radius_flow(&server).login(&presenter),
            )
            .await
            .unwrap()
            .expect_err("stop before visiting the presented URL");
            let notices = presenter.notices.into_inner().unwrap();
            assert!(notices.len() <= 1);
            if notices.is_empty() {
                assert!(matches!(error, ProviderError::Config(_)));
                assert!(!format!("{error:?} {error}").contains("CANARY"));
            } else {
                assert!(matches!(error, ProviderError::LoginCancelled { .. }));
            }
            let rust = observe_endpoint(browser, notices.first());
            let rust_wire = endpoint_wire(&server).await;
            let wire = vec![if browser {
                json!({"method": "GET", "path": "/v1/oauth", "valid": true})
            } else {
                json!({"method": "POST", "path": "/v1/oauth/device", "valid": true})
            }];
            assert_eq!(rust_wire, wire);
            let mut pi = Value::Null;
            if let Some(snapshot) = &snapshot {
                server.reset().await;
                mount_interactive_endpoint(&server, browser, endpoint).await;
                pi = observe_pi(snapshot.clone(), server.uri(), &["endpoint", mode]).await;
                assert_eq!(endpoint_wire(&server).await, wire);
            }
            assert!(
                tokio::net::TcpListener::bind((RADIUS_CALLBACK_HOST, RADIUS_CALLBACK_PORT))
                    .await
                    .is_ok()
            );
            let observation = json!({"presented": accepted, "normalized": accepted,
                                     "pkce_query": (browser && accepted).then_some(true)});
            if snapshot.is_some() {
                assert_eq!(pi, observation, "Pi {mode} {label}");
            }
            expected.push(observation);
            rows.push(
                json!({"mode": mode, "case": label, "pi": pi, "rust": rust, "wire": rust_wire}),
            );
        }
    }
    println!("RADIUS_ENDPOINT_PAIR {}", json!(rows));
    for (record, expected) in rows.iter().zip(expected) {
        assert_eq!(
            record["rust"], expected,
            "Rust {} {}",
            record["mode"], record["case"]
        );
    }
}

struct ExpiryCase {
    label: &'static str,
    issued: i64,
    rotated: i64,
    minimum: Option<u64>,
    outcomes: &'static [&'static str],
}

async fn mount_expiry_exchange(server: &MockServer, case: &ExpiryCase) {
    mount_radius_device_start(server, radius_device_start(1.into())).await;
    for (grant, access, refresh, ttl) in [
        (
            "device_code",
            "radius-access-1",
            "radius-refresh-1",
            case.issued,
        ),
        (
            "refresh_token",
            "radius-access-2",
            "radius-refresh-2",
            case.rotated,
        ),
    ] {
        let body = if grant == "device_code" {
            "device_code=radius-device-1"
        } else {
            "refresh_token=radius-refresh-1"
        };
        Mock::given(method("POST"))
            .and(path("/v1/oauth/token"))
            .and(wiremock::matchers::body_string_contains(body))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": access, "refresh_token": refresh, "expires_in": ttl,
            })))
            .mount(server)
            .await;
    }
}

fn expiry_metadata(expires: Option<time::OffsetDateTime>, ttl: i64) -> &'static str {
    let remaining = (expires.expect("known token expiry") - time::OffsetDateTime::now_utc())
        .whole_milliseconds();
    if (remaining - i128::from(ttl) * 1000).abs() < 5000 {
        "service"
    } else if (remaining - i128::from(ttl - 60) * 1000).abs() < 5000 {
        "margin"
    } else {
        "unexpected"
    }
}

fn token_identity(access: &str) -> &'static str {
    match access {
        "radius-access-1" => "issued",
        "radius-access-2" => "rotated",
        _ => panic!("unrecognized controlled access token"),
    }
}

async fn expiry_wire(server: &MockServer) -> Vec<&'static str> {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|request| {
            assert_eq!(request.method.as_str(), "POST");
            assert!(request.url.query().is_none());
            let values: Vec<_> = url::form_urlencoded::parse(&request.body).collect();
            let exact = |form: &[(&str, &str)]| {
                values.len() == form.len()
                    && form.iter().all(|&(key, value)| {
                        values
                            .iter()
                            .any(|(name, field)| name == key && field == value)
                    })
            };
            match request.url.path() {
                "/v1/oauth/device"
                    if exact(&[
                        ("client_id", "pi-gateway"),
                        ("scope", "gateway offline_access"),
                    ]) =>
                {
                    "device-start"
                }
                "/v1/oauth/token"
                    if exact(&[
                        ("client_id", "pi-gateway"),
                        ("device_code", "radius-device-1"),
                        ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                    ]) =>
                {
                    "device-exchange"
                }
                "/v1/oauth/token"
                    if exact(&[
                        ("client_id", "pi-gateway"),
                        ("grant_type", "refresh_token"),
                        ("refresh_token", "radius-refresh-1"),
                    ]) =>
                {
                    "refresh"
                }
                _ => panic!("unexpected path or grant at the gateway"),
            }
        })
        .collect()
}

async fn observe_rust_expiry(server: &MockServer, case: &ExpiryCase) -> Value {
    let store = Arc::new(opi_ai::mutation::InMemoryCredentialStore::new());
    let mut models = Models::new();
    models.set_credential_store(store.clone());
    let route = "radius-expiry-test";
    models
        .register_oauth_route(
            Box::new(opi_ai::test_support::MockProvider::new_with_models(
                route,
                vec![],
                vec![],
            )),
            Arc::new(custom_radius_flow(
                server.uri(),
                "radius-expiry-flow",
                "Radius Test",
            )),
            Default::default(),
        )
        .unwrap();
    let presenter = ScriptedPresenter::default();
    *presenter.forced_method.lock().unwrap() = Some(OAuthLoginMethod::DeviceCode);
    let issued = models
        .login(route, &presenter)
        .await
        .expect("device login ACK");
    assert_eq!(token_identity(issued.access.expose_secret()), "issued");
    let issued_expiry = expiry_metadata(issued.expires_at, case.issued);
    let mut outcomes = Vec::new();
    for _ in case.outcomes {
        let cancel = CancellationToken::new();
        let options = ChatAuthOptions {
            min_oauth_validity: case.minimum.map(Duration::from_secs),
            ..Default::default()
        };
        let outcome = models
            .get_chat_auth_with_options(route, None, options, &cancel)
            .await;
        outcomes.push(match outcome {
            Ok(Some(resolved)) => token_identity(resolved.auth().secret.expose_secret()),
            Err(ModelsError::AuthResolution { error, .. }) => match error.as_ref() {
                ProviderError::AuthFailed(summary)
                    if summary.to_string().contains("expires too soon") =>
                {
                    "too-short"
                }
                ProviderError::AuthFailed(summary)
                    if summary
                        .to_string()
                        .contains("expired before acknowledgement") =>
                {
                    "expired"
                }
                _ => panic!("unexpected Radius auth error: {error}"),
            },
            other => panic!("unexpected Radius auth lookup: {other:?}"),
        });
    }
    let Some(Credential::OAuthToken {
        access,
        refresh,
        expires_at,
        ..
    }) = store.read(route).await.unwrap()
    else {
        panic!("missing acknowledged Radius credential");
    };
    let stored = token_identity(access.expose_secret());
    assert!(match stored {
        "issued" => refresh.expose_secret() == "radius-refresh-1",
        "rotated" => refresh.expose_secret() == "radius-refresh-2",
        _ => false,
    });
    let stored_expiry = expiry_metadata(
        expires_at,
        if stored == "issued" {
            case.issued
        } else {
            case.rotated
        },
    );
    json!({"issued_expiry": issued_expiry, "outcomes": outcomes, "stored": stored, "stored_expiry": stored_expiry})
}

#[tokio::test]
async fn radius_reuse_window_and_rotation_keep_service_expiry() {
    let server = radius_browser_peer().await;
    let snapshot = std::env::var_os(PI_SNAPSHOT_ENV);
    let mut rows = Vec::new();
    let mut expected = Vec::new();
    for case in [
        ExpiryCase {
            label: "reuse",
            issued: 390,
            rotated: 900,
            minimum: None,
            outcomes: &["issued", "issued"],
        },
        ExpiryCase {
            label: "near-expiry",
            issued: 330,
            rotated: 900,
            minimum: None,
            outcomes: &["rotated", "rotated"],
        },
        ExpiryCase {
            label: "short-refresh",
            issued: 330,
            rotated: 30,
            minimum: None,
            outcomes: &["rotated"],
        },
        ExpiryCase {
            label: "explicit-minimum",
            issued: 390,
            rotated: 430,
            minimum: Some(400),
            outcomes: &["too-short"],
        },
        ExpiryCase {
            label: "expired-refresh",
            issued: 120,
            rotated: -1,
            minimum: None,
            outcomes: &["expired"],
        },
    ] {
        server.reset().await;
        mount_expiry_exchange(&server, &case).await;
        let rust = observe_rust_expiry(&server, &case).await;
        let rust_wire = expiry_wire(&server).await;
        let mut pi = Value::Null;
        let mut pi_wire = Vec::new();
        if let Some(snapshot) = &snapshot {
            server.reset().await;
            mount_expiry_exchange(&server, &case).await;
            pi = observe_pi(
                snapshot.clone(),
                server.uri(),
                &[
                    "expiry",
                    &case.issued.to_string(),
                    &case.rotated.to_string(),
                    &case
                        .minimum
                        .map_or_else(|| "default".into(), |min| min.to_string()),
                    &case.outcomes.len().to_string(),
                ],
            )
            .await;
            pi_wire = expiry_wire(&server).await;
        }
        let mut wire = vec!["device-start", "device-exchange"];
        let stored = if case.label == "reuse" {
            "issued"
        } else {
            wire.push("refresh");
            "rotated"
        };
        let outcomes = if case.label == "expired-refresh" {
            &["rotated"][..]
        } else {
            case.outcomes
        };
        if snapshot.is_some() {
            assert_eq!(
                pi,
                json!({"issued_expiry": "margin", "outcomes": outcomes, "stored": stored, "stored_expiry": "margin"}),
                "Pi {}",
                case.label
            );
            assert_eq!(pi_wire, wire, "Pi {} wire", case.label);
        }
        let result = json!({"issued_expiry": "service", "outcomes": case.outcomes, "stored": stored, "stored_expiry": "service"});
        expected.push((result, wire));
        rows.push(json!({"case": case.label, "issued_ttl": case.issued, "refresh_ttl": case.rotated, "minimum": case.minimum,
                         "pi": pi, "pi_wire": pi_wire, "rust": rust, "rust_wire": rust_wire}));
    }
    println!("RADIUS_EXPIRY_PAIR {}", json!(rows));
    for (row, (result, wire)) in rows.iter().zip(expected) {
        assert_eq!(row["rust"], result, "Rust {}", row["case"]);
        assert_eq!(row["rust_wire"], json!(wire), "Rust {} wire", row["case"]);
    }
}
