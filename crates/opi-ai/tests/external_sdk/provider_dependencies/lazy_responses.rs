//! Registration, setup and repeated dispatch through the public Responses adapter.

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use opi_ai::api::SimpleOptions;
use opi_ai::model_info::{ThinkingLevel, ThinkingLevelMap, ThinkingLevelMapping};
use opi_ai::provider::ThinkingConfig;
use opi_ai::providers::openai_responses::OpenAiResponsesProvider;
use opi_telemetry::AttributeValue;
use opi_telemetry::memory::Recorder;
use wiremock::matchers::{header, path};

use super::super::fixtures::user_request;
use super::*;

const PROVIDER: &str = "lazy-responses";
const MODEL: &str = "gpt-4o";
const CASES: &[&str] = &[
    "pre-cancel",
    "missing-auth",
    "cancel-auth",
    "first-http-failure",
    "recover",
    "reuse",
    "direct",
];
const WAIT: Duration = Duration::from_secs(8);

#[derive(Default)]
struct FixtureAuth {
    calls: AtomicUsize,
    pending: Notify,
}

impl AuthResolver for FixtureAuth {
    fn resolve(&self) -> BoxAuthFuture<'_, Result<ResolvedAuth, ProviderError>> {
        Box::pin(async {
            match self.calls.fetch_add(1, Ordering::SeqCst) {
                0 => Err(ProviderError::CredentialNeeded {
                    provider_id: PROVIDER.into(),
                }),
                1 => {
                    self.pending.notify_one();
                    std::future::pending().await
                }
                _ => Ok(fixture_auth(WireApi::OpenAiResponses)),
            }
        })
    }
}

async fn rust_rows(peer: &MockServer) -> Vec<Value> {
    let base_url = format!("{}/v1", peer.uri());
    let model = ModelInfo::new(
        MODEL,
        MODEL,
        WireApi::OpenAiResponses,
        ModelCapabilities::new(200_000, 8_192)
            .with_streaming(true)
            .with_thinking(true),
    )
    .with_base_url(base_url)
    .with_thinking_level_map(
        ThinkingLevelMap::reasoning_default()
            .with_mapping(ThinkingLevel::Medium, ThinkingLevelMapping::Unsupported),
    );
    let provider = Arc::new(OpenAiResponsesProvider::for_route(
        Some(peer.uri()),
        PROVIDER.into(),
        Default::default(),
        vec![model.clone()],
        Arc::new(HttpClient::new()),
    ));
    let api = Arc::new(OpenAiResponsesChatApi::new(provider, model.clone()).unwrap());
    let resolver = Arc::new(FixtureAuth::default());
    let mut models = Models::new();
    let handle = models
        .register_chat_api(api, resolver.clone(), AuthProvenanceSource::Static)
        .unwrap();
    assert_eq!(resolver.calls.load(Ordering::SeqCst), 0);
    assert!(models.get_models(Some(PROVIDER)).is_empty());
    assert!(peer.received_requests().await.unwrap().is_empty());

    let record = ChatModelRecord::new(PROVIDER, model);
    let mut rows = Vec::new();
    for (index, &case) in CASES.iter().enumerate() {
        let recorder = Recorder::default();
        let hooks = Arc::new(Mutex::new(Vec::new()));
        let sent = Arc::new(Notify::new());
        let mut request = user_request(MODEL, "say hello");
        request.cache_retention = CacheRetention::Disabled;
        request.session_id = Some("disabled-cache-session".into());
        request.timeout = Some(WAIT);
        request.extra_headers = vec![("x-fixture-case".into(), case.into())];
        request.thinking = ThinkingConfig {
            enabled: true,
            level: ThinkingLevel::Medium,
            budget_tokens: None,
        };
        request.callbacks = RequestCallbacks::new()
            .with_async_on_payload({
                let hooks = hooks.clone();
                move |body| {
                    let hooks = hooks.clone();
                    async move {
                        hooks.lock().unwrap().push(json!(["payload"]));
                        Ok(Some(body))
                    }
                }
            })
            .with_async_on_response({
                let hooks = hooks.clone();
                let sent = sent.clone();
                move |status, _headers| {
                    let hooks = hooks.clone();
                    let sent = sent.clone();
                    async move {
                        hooks.lock().unwrap().push(json!(["response", status]));
                        sent.notify_one();
                        Ok(())
                    }
                }
            });
        if case != "direct" {
            request.telemetry_context = Some(recorder.context());
        }
        let cancel = request.cancel.clone();
        if case == "pre-cancel" {
            cancel.cancel();
        }
        let calls_before = resolver.calls.load(Ordering::SeqCst);
        let mut call = if case == "direct" {
            let mut options = OpenAiResponsesOptions::default();
            options.reasoning_effort = Some(ThinkingLevel::High);
            models.stream_direct(
                record.clone(),
                request,
                handle.options(options),
                fixture_auth(WireApi::OpenAiResponses),
            )
        } else {
            models.stream_simple(record.clone(), request, SimpleOptions::default())
        };
        let start = recorder.spans();
        let reasoning = start
            .first()
            .and_then(|span| match span.attributes.get("reasoning") {
                Some(AttributeValue::String(value)) => Some(value.clone()),
                _ => None,
            });
        assert!(start.iter().all(|span| span.end_sequence.is_none()));
        if case == "cancel-auth" {
            tokio::time::timeout(WAIT, resolver.pending.notified())
                .await
                .unwrap();
            cancel.cancel();
        }
        let before_iteration = if index >= 3 {
            tokio::time::timeout(WAIT, sent.notified()).await.is_ok()
        } else {
            false
        };
        let (events, result) = tokio::time::timeout(WAIT, async {
            let mut events = Vec::new();
            while let Some(item) = call.next().await {
                events.push(match item {
                    Ok(event) => serde_json::to_value(event).unwrap()["type"].clone(),
                    Err(_) => json!("error"),
                });
            }
            (events, call.result_after_cleanup().await)
        })
        .await
        .unwrap_or_else(|_| panic!("{case}: stream failed to finish"));
        let message = match &result {
            Ok(message) => message,
            Err(error) => error.message(),
        };
        let settled = recorder.spans();
        rows.push(json!({
            "case": case, "auth_calls": resolver.calls.load(Ordering::SeqCst) - calls_before,
            "before_iteration": before_iteration, "hooks": *hooks.lock().unwrap(),
            "events": events, "stop": message.stop_reason, "text": message_text(message),
            "reasoning": reasoning,
            "spans": start.len(), "settled": settled.iter().filter(|span| span.end_sequence.is_some()).count(),
        }));
    }
    rows
}

fn pi_rows(snapshot: &Path, peer: &str) -> Value {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join(
        "../../scripts/pi-sdk-conformance/differential/tools/hosts/observe_lazy_responses.mjs",
    );
    let mut command = std::process::Command::new("node");
    command.arg(script).arg(snapshot).arg(peer);
    command.env_clear();
    for name in ["PATH", "SystemRoot", "WINDIR", "TEMP", "TMP", "TMPDIR"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    let output = command.output().expect("run pinned Pi observer");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("decode pinned Pi observation")
}

async fn wire_rows(peer: &MockServer) -> Vec<Value> {
    peer.received_requests().await.unwrap().iter().map(|request| {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        json!({
            "method": request.method.as_str(), "path": request.url.path(),
            "case": request.headers["x-fixture-case"].to_str().unwrap(),
            "authorized": request.headers.get("authorization").and_then(|header| header.to_str().ok())
                == Some("Bearer local-provider-key"),
            "effort": body["reasoning"]["effort"],
            "cache_key": body.get("prompt_cache_key").is_some(),
            "affinity": request.headers.contains_key("session-id")
                || request.headers.contains_key("x-client-request-id"),
        })
    }).collect()
}

#[tokio::test]
async fn public_responses_defers_first_send_and_preserves_requested_reasoning() {
    let peer = loopback_peer().await;
    let fixture: Value = serde_json::from_str(FIXTURE).unwrap();
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .and(header("x-fixture-case", "first-http-failure"))
        .respond_with(ResponseTemplate::new(403).set_body_json(json!({
            "error": {"type": "permission_error", "message": "fixture denied"}
        })))
        .with_priority(1)
        .mount(&peer)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(fixture_stream(&fixture, "responses", "success"))
        .mount(&peer)
        .await;
    let rust = rust_rows(&peer).await;
    let wire = wire_rows(&peer).await;
    let snapshot = std::env::var_os("OPI_PI_PROVIDER_SNAPSHOT");
    let pi = if let Some(snapshot) = snapshot {
        let origin = peer.uri();
        let trace = tokio::task::spawn_blocking(move || pi_rows(Path::new(&snapshot), &origin))
            .await
            .unwrap();
        assert_eq!(
            wire_rows(&peer).await[wire.len()..],
            wire,
            "paired wire requests"
        );
        Some(trace)
    } else {
        None
    };
    println!(
        "LAZY_RESPONSES_PAIR {}",
        json!({"rust": rust, "pi": pi, "wire": wire})
    );
    let expected_wire: Vec<_> = CASES[3..]
        .iter()
        .map(|case| {
            json!({
                "method": "POST", "path": "/v1/responses", "case": case, "authorized": true,
                "effort": "high", "cache_key": false, "affinity": false,
            })
        })
        .collect();
    assert_eq!(wire, expected_wire);
    let expected: Vec<_> = CASES
        .iter()
        .enumerate()
        .map(|(index, case)| {
            let (stop, events, text, hooks) = match index {
                0 | 2 => ("aborted", json!(["error"]), "", json!([])),
                1 => ("error", json!(["error"]), "", json!([])),
                3 => (
                    "error",
                    json!(["error"]),
                    "",
                    json!([["payload"], ["response", 403]]),
                ),
                _ => (
                    "stop",
                    json!(["start", "text_start", "text_delta", "text_end", "done"]),
                    "Hello",
                    json!([["payload"], ["response", 200]]),
                ),
            };
            json!({
                "case": case, "auth_calls": usize::from(index > 0 && index < 6),
                "before_iteration": index >= 3, "hooks": hooks, "events": events,
                "stop": stop, "text": text, "reasoning": (index < 6).then_some("medium"),
                "spans": usize::from(index < 6), "settled": usize::from(index < 6),
            })
        })
        .collect();
    if let Some(pi) = pi {
        assert_eq!(pi["cases"], json!(expected), "pinned Pi calls");
    }
    assert_eq!(rust, expected, "Rust call setup and telemetry");
}
