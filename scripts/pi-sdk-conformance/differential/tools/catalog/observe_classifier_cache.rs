//! Standalone consumer of the public opi-ai release library.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use opi_ai::api::ClassifierApi;
use opi_ai::api::llama_cpp_classify::{
    LlamaCppClassifyApi, LlamaCppClassifyOptions, default_llama_classifier_record,
};
use opi_ai::auth::{AuthScheme, StaticAuthResolver};
use opi_ai::callbacks::RequestCallbacks;
use opi_ai::classifier::{
    ClassifierAnswer, ClassifierCall, ClassifierContext, ClassifierQuestion, ClassifierResult,
    ClassifierStopReason,
};
use opi_ai::http::HttpClient;
use opi_ai::models::Models;
use opi_ai::provider::ProviderError;
use opi_ai::{AuthProvenanceSource, AuthResolver, BoxAuthFuture, ResolvedAuth};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

fn field<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap()
}

#[derive(Default)]
struct FixtureAuth(Mutex<Option<ResolvedAuth>>);

impl AuthResolver for FixtureAuth {
    fn resolve(&self) -> BoxAuthFuture<'_, Result<ResolvedAuth, ProviderError>> {
        let auth = self.0.lock().unwrap().clone().unwrap();
        Box::pin(async move { Ok(auth) })
    }
}

fn context() -> ClassifierContext {
    ClassifierContext {
        state: json!({ "fixture": "cache" }),
        questions: [(
            "approved".into(),
            ClassifierQuestion::Bool {
                instructions: "Inspect the fixture".into(),
                true_criteria: "Fixture found".into(),
                false_criteria: "Fixture missing".into(),
            },
        )]
        .into(),
        images: None,
    }
}

fn trace(mut events: Vec<Value>, result: ClassifierResult) -> Value {
    let stop = match result.stop_reason {
        ClassifierStopReason::Stop => "stop",
        ClassifierStopReason::Error => "error",
        ClassifierStopReason::Aborted => "aborted",
    };
    events.push(json!(["result", stop]));
    let probability = match result.answers.get("approved") {
        Some(ClassifierAnswer::Bool { probability }) => Some(*probability),
        None => None,
        _ => panic!("unexpected answer"),
    };
    let cause = match result.error {
        None => None,
        Some(ProviderError::Cancelled) => Some("cancelled"),
        Some(ProviderError::Config(_)) => Some("config"),
        Some(_) => Some("provider"),
    };
    json!({
        "events": events, "probability": probability, "error": result.error_message, "cause": cause,
        "api": result.api, "provider": result.provider, "id": result.model,
    })
}

async fn until(path: &Path) {
    tokio::time::timeout(Duration::from_secs(8), async {
        while !path.is_file() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("HTTP peer checkpoint");
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let path = std::env::args_os().nth(1).unwrap();
    let path = Path::new(&path);
    let fixture: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let origin = field(&fixture, "origin");
    let peer: std::net::SocketAddrV4 = origin.strip_prefix("http://").unwrap().parse().unwrap();
    assert!(peer.ip().is_loopback());
    let mut record = default_llama_classifier_record();
    record.provider_id = "llama-cpp".into();
    record.base_url = format!("{origin}/v1");
    let http = HttpClient::new();
    let auth = Arc::new(FixtureAuth::default());
    let mut models = Models::new();
    let mut handle = register(&mut models, &http, &record, auth.clone());
    let mut direct = LlamaCppClassifyApi::new(http.clone(), record.clone());
    let mut rows = serde_json::Map::new();
    for step in fixture["steps"].as_array().unwrap() {
        if step["reset"] == true {
            // Drop the prior SDK owner. Keeping the model/endpoint fixed
            // separates adapter lifetime from catalog key changes.
            models = Models::new();
            handle = register(&mut models, &http, &record, auth.clone());
            direct = LlamaCppClassifyApi::new(http.clone(), record.clone());
        }
        let mut record = record.clone();
        record.id = field(step, "model").into();
        record.base_url = format!("{origin}{}", field(step, "base"));
        let mut resolved =
            StaticAuthResolver::new(AuthScheme::Bearer, field(step, "key").to_owned().into())
                .resolve()
                .await
                .unwrap();
        resolved.account_id = step["account"].as_str().map(str::to_owned);
        *auth.0.lock().unwrap() = Some(resolved.clone());
        let name = field(step, "name");
        let events = Arc::new(Mutex::new(Vec::new()));
        let payload = events.clone();
        let head = events.clone();
        let cancel = CancellationToken::new();
        let cancel_head = cancel.clone();
        let mode = field(step, "mode");
        let cancel_after_head = mode == "hold-completion";
        let call = ClassifierCall {
            cancel: cancel.clone(),
            timeout: Some(Duration::from_secs(5)),
            extra_headers: vec![("x-fixture-step".into(), name.into())],
            callbacks: RequestCallbacks::new()
                .with_on_payload(Arc::new(move |body| {
                    payload
                        .lock()
                        .unwrap()
                        .push(json!(["payload", body["n_probs"]]));
                    let mut body = body.clone();
                    body["fixture_hook"] = json!("applied");
                    Ok(Some(body))
                }))
                .with_on_response(Arc::new(move |status, _| {
                    head.lock().unwrap().push(json!(["response", status]));
                    if cancel_after_head {
                        cancel_head.cancel();
                    }
                    Ok(())
                })),
            ..Default::default()
        };
        if mode == "pre-cancel" {
            cancel.cancel();
        }
        let options = LlamaCppClassifyOptions {
            temperature: None,
            max_retries: 0,
            max_retry_delay_ms: None,
        };
        let future = match field(step, "entry") {
            "native" => direct.classify_prepared(record, context(), options, resolved, call),
            "typed" => models.classify_native(record, context(), call, handle.options(options)),
            "models" => models.classify(record, context(), call),
            other => panic!("unknown entry {other}"),
        };
        let result = if mode == "hold-tokens" {
            let marker = path.with_file_name(format!("{name}.hold"));
            let (result, ()) = tokio::join!(future, async {
                until(&marker).await;
                cancel.cancel();
            });
            result
        } else {
            future.await
        };
        rows.insert(
            name.into(),
            trace(std::mem::take(&mut *events.lock().unwrap()), result),
        );
    }
    println!("{}", Value::Object(rows));
}

fn register(
    models: &mut Models,
    http: &HttpClient,
    record: &opi_ai::classifier::ClassifierModelRecord,
    auth: Arc<FixtureAuth>,
) -> opi_ai::models::ClassifierApiHandle<LlamaCppClassifyOptions> {
    models
        .register_classifier_api(
            Arc::new(LlamaCppClassifyApi::new(http.clone(), record.clone())),
            auth,
            AuthProvenanceSource::Static,
        )
        .unwrap()
}
