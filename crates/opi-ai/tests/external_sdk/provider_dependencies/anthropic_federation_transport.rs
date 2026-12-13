//! Both SDKs send synthetic grants to the same live HTTP and TLS loopback peers.

use super::*;
use crate::tls_fixtures::{
    CERT_CA, CERT_SERVER_EXPIRED, CERT_SERVER_RSA, CERT_SERVER_WRONGHOST, KEY_SERVER_EXPIRED,
    KEY_SERVER_RSA, KEY_SERVER_WRONGHOST,
};
use http_body_util::{BodyExt, Full};
use hyper::{Request as HttpRequest, Response, body::Bytes, body::Incoming, service::service_fn};
use hyper_util::rt::{TokioExecutor, TokioIo};
use opi_ai::http::{RedirectPolicy, TlsOptions};
use opi_ai::providers::collection::{BuiltinOverrides, register_builtin};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
use std::collections::BTreeSet;
use std::convert::Infallible;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio_rustls::LazyConfigAcceptor;

const CASES: &str = include_str!("../../data/pi-1.6.1-anthropic-federation-transport.json");
const MODEL: &str = "claude-haiku-4-5";
const ASSERTION: &str = "fixture-identity-jwt";
const ACCESS: &str = "fixture-federated-access";
const USERINFO: &str = "fixture-url-userinfo";
const GRANT_ID: &str = "fixture-grant-id";
const BETA: &str = "oauth-2025-04-20,oidc-federation-2026-04-01";

#[tokio::test]
async fn anthropic_federation_redirects() {
    observe_cases("redirects").await;
}

#[tokio::test]
async fn anthropic_federation_tls_and_alpn() {
    observe_cases("tls").await;
}

async fn observe_cases(group: &str) {
    let cases: Value = serde_json::from_str(CASES).unwrap();
    let streams: Value = serde_json::from_str(FIXTURE).unwrap();
    let sse = Arc::new(fixture_stream_body(&streams, "anthropic", "success"));
    let snapshot = std::env::var_os("OPI_PI_PROVIDER_SNAPSHOT").map(PathBuf::from);
    let temp = tempfile::tempdir().unwrap();
    let ca = temp.path().join("ca.pem");
    std::fs::write(&ca, CERT_CA).unwrap();
    let mut cases_and_peers = Vec::new();
    for (name, spec) in cases[group].as_object().unwrap() {
        let peer = Peers::start(spec.clone(), sse.clone());
        let calls = tokio::time::timeout(Duration::from_secs(15), observe_rust(&peer.source, spec))
            .await
            .unwrap_or_else(|_| panic!("{name}: Rust did not settle"));
        let rust = peer.take_observations(calls);
        cases_and_peers.push((name, spec, peer, rust));
    }
    let upstream = if let Some(snapshot) = snapshot {
        let inputs: Vec<_> = cases_and_peers
            .iter()
            .map(|(name, _, peer, _)| (name, &peer.source))
            .collect();
        Some(
            upstream_observer(
                snapshot,
                "observe_anthropic_federation_transport.mjs",
                [
                    group.into(),
                    json!(inputs).to_string(),
                    ca.to_string_lossy().into_owned(),
                ],
            )
            .await,
        )
    } else {
        None
    };
    let mut failures = Vec::new();
    for (name, spec, peer, rust) in cases_and_peers {
        let pi = upstream
            .as_ref()
            .map(|upstream| peer.take_observations(upstream[name].clone()));
        println!(
            "PROVIDER_WIRE {}",
            json!({"provider": "anthropic-federation-transport", "case": name, "rust": rust, "pi": pi})
        );
        check_rust(name, spec, &rust, &mut failures);
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

fn check_rust(name: &str, spec: &Value, observed: &Value, failures: &mut Vec<String>) {
    let mut check = |label, actual: Value, expected: Value| {
        if actual != expected {
            failures.push(format!(
                "{name} {label}: observed {actual}, expected {expected}"
            ));
        }
    };
    let requests = observed["requests"].as_array().unwrap();
    let connected = if spec["userinfo"] == true {
        json!([])
    } else {
        json!(["source"])
    };
    check(
        "connected peers",
        observed["connections"].clone(),
        connected,
    );
    let tls = spec["tls"].is_string();
    let offers = if tls {
        json!([["http/1.1"]])
    } else {
        json!([])
    };
    check("ClientHello ALPN", observed["alpn_offered"].clone(), offers);
    let expected_wire = spec.get("wire").cloned().unwrap_or_else(|| {
        let hops = spec["repeat"].as_u64().unwrap();
        let mut wire: Vec<_> = (0..=hops.min(20))
            .map(|index| format!("source:POST:{index}"))
            .collect();
        if hops == 20 {
            wire.push("source:POST:messages".into());
        }
        json!(wire)
    });
    check(
        "wire",
        json!(requests.iter().map(|row| &row["send"]).collect::<Vec<_>>()),
        expected_wire,
    );
    for row in requests {
        let send = row["send"].as_str().unwrap();
        let model = send.ends_with(":messages");
        let post = send.contains(":POST:");
        check("protocol", row["protocol"].clone(), json!("HTTP/1.1"));
        check(
            "ALPN",
            row["alpn"].clone(),
            if tls { json!("http/1.1") } else { Value::Null },
        );
        check(
            "credential body",
            row["grant_body"].clone(),
            json!(post && !model),
        );
        check("empty GET body", row["empty_body"].clone(), json!(!post));
        check(
            "content type",
            row["content_type"].clone(),
            if post {
                json!("application/json")
            } else {
                Value::Null
            },
        );
        check(
            "auth",
            row["auth"].clone(),
            if model {
                json!("federated")
            } else {
                Value::Null
            },
        );
        check("API key", row["api_key"].clone(), json!(false));
        check("referrer", row["referrer"].clone(), json!(false));
        let query = if model {
            json!("beta=true")
        } else if name == "relative_query" && row["route"] == "1" {
            json!("source=relative")
        } else {
            Value::Null
        };
        check("query", row["query"].clone(), query);
        check(
            "version",
            row["version"].clone(),
            if model {
                json!("2023-06-01")
            } else {
                Value::Null
            },
        );
        check(
            "beta",
            row["beta"].clone(),
            json!(if model { "oauth-2025-04-20" } else { BETA }),
        );
        check(
            "model header",
            row["model_header"].clone(),
            if model && spec["retry"].is_null() {
                json!("model")
            } else {
                Value::Null
            },
        );
        check(
            "call header",
            row["call_header"].clone(),
            if model { json!("call") } else { Value::Null },
        );
        if !model {
            check(
                "grant user agent",
                row["ua"].clone(),
                json!("Anthropic/JS 0.129.0"),
            );
        }
    }
    let calls = observed["calls"].as_array().unwrap();
    check(
        "call count",
        json!(calls.len()),
        json!(spec["calls"].as_u64().unwrap_or(1)),
    );
    for call in calls {
        let ok = spec["failure"].is_null();
        check("failure", call["failure"].clone(), spec["failure"].clone());
        let kind = if ok {
            Value::Null
        } else if spec["userinfo"] == true {
            json!("config")
        } else {
            json!("auth")
        };
        check("kind", call["kind"].clone(), kind);
        check(
            "stop",
            call["stop"].clone(),
            json!(if ok { "stop" } else { "error" }),
        );
        check(
            "grant identity",
            call["grant_id"].clone(),
            json!(spec["failure"].is_number()),
        );
        check("error privacy", call["private_error"].clone(), json!(false));
        check(
            "events",
            call["events"].clone(),
            if ok {
                json!([
                    ["start"],
                    ["text_start"],
                    ["text_delta", 0, "Hello"],
                    ["text_end"],
                    ["done"]
                ])
            } else {
                json!([["error"]])
            },
        );
        check(
            "payload hook count",
            json!(
                call["hooks"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|v| **v == json!("payload"))
                    .count()
            ),
            json!(1),
        );
        let responses = if !ok {
            json!([])
        } else if spec["retry"] == 1 {
            json!([503, 200])
        } else {
            json!([200])
        };
        check(
            "onResponse",
            json!(
                call["hooks"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|v| v.is_number())
                    .collect::<Vec<_>>()
            ),
            responses,
        );
    }
}

async fn observe_rust(endpoint: &str, spec: &Value) -> Value {
    let temp = tempfile::tempdir().unwrap();
    let identity = temp.path().join("identity.jwt");
    std::fs::write(&identity, format!(" \t{ASSERTION}\n")).unwrap();
    let env = [
        ("ANTHROPIC_FEDERATION_RULE_ID", "fixture-rule"),
        ("ANTHROPIC_ORGANIZATION_ID", "fixture-org"),
        ("ANTHROPIC_IDENTITY_TOKEN_FILE", identity.to_str().unwrap()),
        ("ANTHROPIC_SERVICE_ACCOUNT_ID", "fixture-service"),
        ("ANTHROPIC_WORKSPACE_ID", "fixture-workspace"),
    ];
    let mut client = HttpClientBuilder::new();
    if spec["trust"] == true {
        client = client.tls(
            TlsOptions::new()
                .with_extra_roots_pem(CERT_CA.as_bytes())
                .unwrap(),
        );
    }
    if let Some(limit) = spec["limit"].as_u64() {
        client = client.redirects(if limit == 0 {
            RedirectPolicy::None
        } else {
            RedirectPolicy::Limited(limit as usize)
        });
    }
    let mut models = Models::new();
    let mut overrides = BuiltinOverrides::default();
    let endpoint = if spec["userinfo"] == true {
        endpoint.replacen("://", &format!("://{USERINFO}@"), 1)
    } else {
        endpoint.to_owned()
    };
    overrides
        .base_urls
        .insert("anthropic".into(), endpoint.clone());
    register_builtin(
        &mut models,
        OwnedRecordingContext::new(&env),
        Arc::new(client.build().unwrap()),
        &overrides,
    )
    .unwrap();
    let mut model = ModelInfo::new(
        MODEL,
        "Fixture Claude",
        WireApi::AnthropicMessages,
        ModelCapabilities::new(200_000, 8192).with_streaming(true),
    )
    .with_base_url(endpoint);
    model.headers = fixture_header_options(&json!({"x-fixture-model":"model"}));
    let record = ChatModelRecord::new("anthropic", model);

    let mut calls = Vec::new();
    for _ in 0..spec["calls"].as_u64().unwrap_or(1) {
        let hooks = Arc::new(Mutex::new(Vec::new()));
        let (payload, response) = (hooks.clone(), hooks.clone());
        let mut request = base_request(&format!("anthropic:{MODEL}"));
        request.timeout = Some(Duration::from_secs(5));
        request.cache_retention = CacheRetention::Disabled;
        request.callbacks = RequestCallbacks::new()
            .with_chat_headers(fixture_header_options(&json!({"x-fixture-call":"call"})))
            .with_on_payload(Arc::new(move |_| {
                payload.lock().unwrap().push(json!("payload"));
                Ok(None)
            }))
            .with_on_response(Arc::new(move |status, _| {
                response.lock().unwrap().push(json!(status));
                Ok(())
            }));
        let (events, result) = if let Some(retries) = spec["retry"].as_u64() {
            let policy = AcquisitionPolicy::with_max_retries(retries as u32);
            let prepared = models
                .prepare_call_with_policy(&request.model.clone(), request, policy)
                .await
                .unwrap();
            loop {
                let mut stream = ChatStream::new(prepared.start_attempt().unwrap());
                let mut events = Vec::new();
                drain(&mut stream, &mut events, &Notify::new()).await;
                let result = stream.result().await;
                if let Some(retry) = prepared.retry_admission().filter(|_| result.is_err()) {
                    tokio::time::sleep(Duration::from_millis(retry.delay_ms)).await;
                    continue;
                }
                break (events, result);
            }
        } else {
            let mut stream = models.stream_simple(record.clone(), request, Default::default());
            let mut events = Vec::new();
            drain(&mut stream, &mut events, &Notify::new()).await;
            (events, stream.result_after_cleanup().await)
        };
        let (message, error, kind) = match &result {
            Ok(message) => (message, String::new(), None),
            Err(failure) => {
                let cause = failure.cause();
                let kind = match cause {
                    ProviderError::AuthFailed(_) => "auth",
                    ProviderError::Config(_) => "config",
                    _ => "other",
                };
                (failure.message(), cause.to_string(), Some(kind))
            }
        };
        let failure = if error.is_empty() {
            Value::Null
        } else if let Some(status) = error
            .split_once("HTTP ")
            .and_then(|(_, rest)| rest.get(..3))
            .and_then(|s| s.parse::<u16>().ok())
        {
            json!(status)
        } else if error.contains("user information") {
            json!("endpoint")
        } else if error.contains("redirect") {
            json!("redirect")
        } else if error.contains("could not be reached") {
            json!("reach")
        } else {
            json!("other")
        };
        calls.push(json!({
            "hooks": &*hooks.lock().unwrap(), "events": events, "text": message_text(message),
            "id": message.response_id, "stop": message.stop_reason, "kind": kind, "failure": failure,
            "grant_id": error.contains(GRANT_ID), "private_error": ([ASSERTION, ACCESS, USERINFO].iter().any(|value| error.contains(value))),
        }));
    }
    json!(calls)
}

struct Peers {
    source: String,
    observations: Arc<Mutex<Observations>>,
    listeners: [JoinHandle<()>; 2],
}

#[derive(Default)]
struct Observations {
    connections: BTreeSet<&'static str>,
    alpn_offered: BTreeSet<Vec<String>>,
    requests: Vec<Value>,
}

impl Drop for Peers {
    fn drop(&mut self) {
        for listener in &self.listeners {
            listener.abort();
        }
    }
}

impl Peers {
    fn start(spec: Value, sse: Arc<String>) -> Self {
        let listeners = [loopback_listener(), loopback_listener()].map(|listener| {
            listener.set_nonblocking(true).unwrap();
            TcpListener::from_std(listener).unwrap()
        });
        let tls = spec["tls"]
            .as_str()
            .map(|alpn| server_tls(alpn, spec["cert"].as_str()));
        let source = format!(
            "{}://{}",
            if tls.is_some() { "https" } else { "http" },
            listeners[0].local_addr().unwrap()
        );
        let other = format!("http://{}", listeners[1].local_addr().unwrap());
        let observations = Arc::new(Mutex::new(Observations::default()));
        let state = Arc::new(PeerState {
            spec,
            sse,
            source: source.clone(),
            other,
            observations: observations.clone(),
        });
        let [source_listener, other_listener] = listeners;
        let listeners = [
            tokio::spawn(listen(source_listener, "source", state.clone(), tls)),
            tokio::spawn(listen(other_listener, "other", state, None)),
        ];
        Self {
            source,
            observations,
            listeners,
        }
    }

    fn take_observations(&self, calls: Value) -> Value {
        let observed = std::mem::take(&mut *self.observations.lock().unwrap());
        json!({"calls": calls, "connections": observed.connections, "alpn_offered": observed.alpn_offered,
               "requests": observed.requests})
    }
}

struct PeerState {
    spec: Value,
    sse: Arc<String>,
    source: String,
    other: String,
    observations: Arc<Mutex<Observations>>,
}

fn server_tls(alpn: &str, cert: Option<&str>) -> Arc<rustls::ServerConfig> {
    let (cert, key) = match cert {
        Some("wrong-host") => (CERT_SERVER_WRONGHOST, KEY_SERVER_WRONGHOST),
        Some("expired") => (CERT_SERVER_EXPIRED, KEY_SERVER_EXPIRED),
        _ => (CERT_SERVER_RSA, KEY_SERVER_RSA),
    };
    let cert = CertificateDer::from_pem_slice(cert.as_bytes()).unwrap();
    let key = PrivateKeyDer::from_pem_slice(key.as_bytes()).unwrap();
    let mut config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(vec![cert], key)
    .unwrap();
    config.alpn_protocols = match alpn {
        "dual" => vec![b"h2".to_vec(), b"http/1.1".to_vec()],
        "h2" => vec![b"h2".to_vec()],
        "h1" => vec![b"http/1.1".to_vec()],
        _ => panic!("unknown ALPN fixture"),
    };
    Arc::new(config)
}

async fn listen(
    listener: TcpListener,
    side: &'static str,
    state: Arc<PeerState>,
    tls: Option<Arc<rustls::ServerConfig>>,
) {
    loop {
        let (stream, _) = listener.accept().await.unwrap();
        state.observations.lock().unwrap().connections.insert(side);
        let (state, tls) = (state.clone(), tls.clone());
        tokio::spawn(async move {
            if let Some(tls) = tls {
                let acceptor = LazyConfigAcceptor::new(rustls::server::Acceptor::default(), stream);
                let Ok(hello) = acceptor.await else { return };
                let alpn = hello
                    .client_hello()
                    .alpn()
                    .into_iter()
                    .flatten()
                    .map(|name| String::from_utf8_lossy(name).into_owned())
                    .collect();
                state.observations.lock().unwrap().alpn_offered.insert(alpn);
                if let Ok(connection) = hello.into_stream(tls).await {
                    let alpn = match connection.get_ref().1.alpn_protocol() {
                        Some(b"h2") => Some("h2"),
                        Some(b"http/1.1") => Some("http/1.1"),
                        _ => None,
                    };
                    serve(connection, side, state, alpn).await;
                }
            } else {
                serve(stream, side, state, None).await;
            }
        });
    }
}

async fn serve(
    io: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    side: &'static str,
    state: Arc<PeerState>,
    alpn: Option<&'static str>,
) {
    let service = service_fn(move |request| respond(request, side, state.clone(), alpn));
    if alpn == Some("h2") {
        let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
            .serve_connection(TokioIo::new(io), service)
            .await;
    } else {
        let _ = hyper::server::conn::http1::Builder::new()
            .serve_connection(TokioIo::new(io), service)
            .await;
    }
}

async fn respond(
    request: HttpRequest<Incoming>,
    side: &str,
    state: Arc<PeerState>,
    alpn: Option<&str>,
) -> Result<Response<Full<Bytes>>, Infallible> {
    let (head, body) = request.into_parts();
    let Ok(body) = body.collect().await else {
        return Ok(Response::builder()
            .status(400)
            .body(Full::default())
            .unwrap());
    };
    let body = body.to_bytes();
    let header = |name| head.headers.get(name).and_then(|value| value.to_str().ok());
    let request_body = serde_json::from_slice::<Value>(&body).ok();
    let route = match head.uri.path() {
        "/v1/oauth/token" => "0",
        "/v1/messages" => "messages",
        path => path
            .strip_prefix("/grant/")
            .or_else(|| path.strip_prefix("/v1/oauth/"))
            .unwrap_or("unexpected"),
    };
    let grant_body = request_body
        == Some(json!({
            "grant_type":"urn:ietf:params:oauth:grant-type:jwt-bearer", "assertion":ASSERTION,
            "federation_rule_id":"fixture-rule", "organization_id":"fixture-org",
            "service_account_id":"fixture-service", "workspace_id":"fixture-workspace",
        }));
    let mut observed = state.observations.lock().unwrap();
    let model_index = observed
        .requests
        .iter()
        .filter(|row| row["route"] == "messages")
        .count();
    observed.requests.push(json!({
        "send": format!("{side}:{}:{route}", head.method), "route": route, "query": head.uri.query(),
        "protocol": format!("{:?}", head.version), "alpn": alpn, "grant_body": grant_body,
        "assertion_arrived": request_body.as_ref().is_some_and(|value| value["assertion"] == ASSERTION),
        "empty_body": body.is_empty(), "content_type": header("content-type"),
        "beta": header("anthropic-beta"), "version": header("anthropic-version"),
        "ua": if route == "messages" { None } else { header("user-agent") },
        "auth": header("authorization").map(|value| if value == format!("Bearer {ACCESS}") { "federated" } else { "other" }),
        "api_key": header("x-api-key").is_some(), "referrer": header("referer").is_some(),
        "model_header": header("x-fixture-model"), "call_header": header("x-fixture-call"),
    }));
    drop(observed);

    let mut response = Response::builder();
    let body = if route == "messages" {
        let status = state.spec["modelStatuses"][model_index]
            .as_u64()
            .unwrap_or(200);
        response = response.status(status as u16);
        if status == 200 {
            response = response.header("content-type", "text/event-stream");
            state.sse.as_str().into()
        } else {
            response = response
                .header("content-type", "application/json")
                .header("retry-after", "0");
            json!({"error":{"type":"overloaded_error","message":"fixture model unavailable"}})
                .to_string()
        }
    } else if let Some((status, location)) = redirect(&state, route, side) {
        response = response.status(status).header("request-id", GRANT_ID);
        if let Some(location) = location {
            response = response.header("location", location);
        }
        String::new()
    } else {
        let status = state.spec["grantStatus"].as_u64().unwrap_or(200);
        response = response
            .status(status as u16)
            .header("request-id", GRANT_ID)
            .header("content-type", "application/json");
        if status == 200 {
            json!({"access_token":ACCESS,"expires_in":3600,"token_type":"Bearer"}).to_string()
        } else {
            json!({"error":"invalid_grant","error_description": ASSERTION,"assertion":ASSERTION})
                .to_string()
        }
    };
    Ok(response.body(Full::new(Bytes::from(body))).unwrap())
}

fn redirect(state: &PeerState, route: &str, side: &str) -> Option<(u16, Option<String>)> {
    if side == "other" {
        return None;
    }
    let index = route.parse::<usize>().ok()?;
    let step = &state.spec["hops"][index];
    let repeated = (index as u64) < state.spec["repeat"].as_u64().unwrap_or(0);
    let status = step[0].as_u64().or(repeated.then_some(307))?;
    let target = step[1].as_str().unwrap_or("same");
    let next = index + 1;
    let location = match target {
        "same" => Some(format!("/grant/{next}")),
        "absolute" => Some(format!("{}/grant/{next}", state.source)),
        "relative" => Some(format!("{next}?source=relative")),
        "other" => Some(format!("{}/grant/{next}", state.other)),
        "userinfo" => Some(
            state.source.replacen("://", &format!("://{USERINFO}@"), 1) + &format!("/grant/{next}"),
        ),
        "invalid" => Some("http://[::invalid".into()),
        "unsupported" => Some("file:///synthetic-fixture".into()),
        "missing" => None,
        _ => panic!("unknown redirect fixture"),
    };
    Some((status as u16, location))
}
