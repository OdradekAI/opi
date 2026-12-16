//! Call the builtin routes from the public SDK linked against ordinary release libraries.
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use opi_ai::auth::{AuthContext, AuthContextError};
use opi_ai::credential::{ApiKeyCredential, Credential, CredentialStore};
use opi_ai::http::{HttpClient, HttpClientBuilder, ProxyConfig, TlsOptions};
use opi_ai::mutation::InMemoryCredentialStore;
use opi_ai::provider::{CacheRetention, ProviderError};
use opi_ai::providers::collection::{BuiltinOverrides, register_builtin};
use opi_ai::stream::AssistantStreamEvent;
use opi_ai::{ChatModelRecord, Models, RequestCallbacks, SimpleOptions};
use serde_json::{Value, json};

#[path = "../../../../../crates/opi-ai/tests/external_sdk/chat_requests.rs"]
mod chat_requests;
use chat_requests::{message_text, user_request};

const SENTINEL: &str = "cloudflare-gateway-binding";
const BINDING_PATH: &str = "/ai-gateway/gateways/fixture-binding";

struct Context(BTreeMap<String, String>);

impl AuthContext for Context {
    fn env(&self, name: &str) -> Result<Option<String>, AuthContextError> {
        Ok(self.0.get(name).cloned())
    }

    fn file_exists(&self, _: &str) -> Result<bool, AuthContextError> {
        Ok(false)
    }
}

async fn observe(models: &Models, case: &Value, worker: &str) -> Value {
    let id = case["id"].as_str().unwrap();
    let provider = case["provider"].as_str().unwrap();
    let api = case["api"].as_str().unwrap();
    let model_id = case["model"].as_str().unwrap();
    let stage = case["stage"].as_str().unwrap();
    let mut model = models
        .get_model(provider, model_id)
        .expect("catalog record");
    let catalog_base = model.base_url.clone();
    let binding = case["mode"] == "binding";
    if binding {
        let route = case["route"].as_str().unwrap();
        model.base_url = Some(format!("{worker}{BINDING_PATH}{route}"));
    } else if let Some(base) = case["base"].as_str() {
        model.base_url = Some(base.to_owned());
    }
    let record = ChatModelRecord::new(provider, model);
    assert_eq!(record.wire_api().as_str(), api);
    let mut request = user_request(&format!("{provider}:{model_id}"), "Gateway fixture");
    request.timeout = Some(Duration::from_secs(7));
    request.cache_retention = CacheRetention::Disabled;
    request.extra_headers.extend([
        ("x-fixture-case".into(), id.into()),
        ("cf-aig-metadata".into(), r#"{"test":"sdk-pair"}"#.into()),
    ]);
    let trace = Arc::new(Mutex::new(Vec::new()));
    let payload_trace = trace.clone();
    let response_trace = trace.clone();
    request.callbacks = RequestCallbacks::new()
        .with_async_on_payload(move |body| {
            let trace = payload_trace.clone();
            async move {
                trace
                    .lock()
                    .unwrap()
                    .push(json!(["payload", body["model"]]));
                Ok(Some(body))
            }
        })
        .with_async_on_response(move |status, headers| {
            let trace = response_trace.clone();
            async move {
                let fields: BTreeMap<_, _> = ["content-type", "cf-aig-log-id", "x-request-id"]
                    .into_iter()
                    .map(|name| {
                        (
                            name,
                            headers
                                .iter()
                                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                                .map(|(_, value)| value),
                        )
                    })
                    .collect();
                trace
                    .lock()
                    .unwrap()
                    .push(json!(["response", status, fields]));
                Ok(())
            }
        });
    if let Some(env) = case["options"]["env"].as_object() {
        request = request.with_auth_env(
            env.iter()
                .map(|(name, value)| (name.clone(), value.as_str().unwrap().into()))
                .collect(),
        );
    }
    let key = if binding {
        Some(SENTINEL)
    } else {
        case["options"]["apiKey"].as_str()
    };
    if let Some(key) = key {
        request = request.with_auth_api_key(key.into());
    }
    let cancel = request.cancel.clone();
    if stage == "pre-cancel" {
        cancel.cancel();
    }
    let mut stream = models.stream_simple(record, request, SimpleOptions::default());
    while let Some(event) = stream.next().await {
        let event = match event {
            Ok(AssistantStreamEvent::Start { .. }) => json!("start"),
            Ok(AssistantStreamEvent::TextStart { .. }) => json!("text_start"),
            Ok(AssistantStreamEvent::TextDelta { delta, .. }) => {
                if stage == "cancel" {
                    cancel.cancel();
                }
                json!(["text_delta", delta])
            }
            Ok(AssistantStreamEvent::TextEnd { .. }) => json!("text_end"),
            Ok(AssistantStreamEvent::Done { .. }) => json!("done"),
            Err(_) => json!("error"),
            Ok(other) => panic!("unexpected event {other:?}"),
        };
        trace.lock().unwrap().push(event);
    }
    let (message, error) = match stream.result_after_cleanup().await {
        Ok(message) => (message, None),
        Err(error) => {
            let (message, cause) = error.into_parts();
            let detail = if matches!(cause, ProviderError::Cancelled) {
                "aborted".into()
            } else {
                cause.to_string()
            };
            (message, Some(detail))
        }
    };
    let usage = &message.usage;
    json!({
        "id": id, "api": api, "catalogBase": catalog_base, "trace": *trace.lock().unwrap(),
        "stop": message.stop_reason, "responseId": message.response_id, "text": message_text(&message),
        "usage": [u64::from(usage.input_tokens), u64::from(usage.output_tokens), u64::from(usage.cache_read_tokens),
                  u64::from(usage.cache_write_tokens), usage.total_tokens.unwrap_or_else(|| usage.bucket_total_tokens())],
        "error": error,
    })
}

async fn exercise(plan: &Value, worker: &str, proxy: &str, ca: &str) -> Value {
    let context = Arc::new(Context(
        serde_json::from_value(plan["ambient"].clone()).unwrap(),
    ));
    let store = Arc::new(InMemoryCredentialStore::new());
    let client: HttpClient = HttpClientBuilder::new()
        .tls(
            TlsOptions::default()
                .with_explicit_roots_pem(&std::fs::read(ca).unwrap())
                .unwrap(),
        )
        .proxy(ProxyConfig {
            url: Some(proxy.into()),
            no_proxy: Some("127.0.0.1".into()),
        })
        .build()
        .unwrap();
    let mut models = Models::new();
    models.set_credential_store(store.clone());
    let client = Arc::new(client);
    register_builtin(
        &mut models,
        context,
        client.clone(),
        &BuiltinOverrides::default(),
    )
    .unwrap();
    let mut rows = Vec::new();
    for case in plan["cases"].as_array().unwrap() {
        let provider = case["provider"].as_str().unwrap();
        store.delete(provider).await.unwrap();
        if let Some(stored) = case["stored"].as_object() {
            let env = stored["env"]
                .as_object()
                .unwrap()
                .iter()
                .map(|(name, value)| (name.clone(), value.as_str().unwrap().into()))
                .collect();
            let credential = Credential::ApiKey(ApiKeyCredential::new(
                stored.get("key").and_then(Value::as_str).map(Into::into),
                env,
            ));
            store.write(provider, &credential).await.unwrap();
        }
        rows.push(observe(&models, case, worker).await);
    }
    let mut raw = Vec::new();
    let url = format!("{worker}{BINDING_PATH}/openai/raw?repeat=one&repeat=two%2Fthree");
    let binary_body =
        futures_util::stream::iter([vec![0_u8, 255], vec![13, 10]].map(Ok::<_, std::io::Error>));
    for (id, request) in [
        (
            "binding-raw-put",
            client
                .client()
                .put(&url)
                .header("content-type", "application/octet-stream")
                .body(reqwest::Body::wrap_stream(binary_body)),
        ),
        ("binding-raw-get", client.client().get(&url)),
    ] {
        let response = request
            .header("x-fixture-case", id)
            .header("cf-aig-authorization", format!("Bearer {SENTINEL}"))
            .timeout(Duration::from_secs(7))
            .send()
            .await
            .unwrap();
        let status = response.status().as_u16();
        let headers: BTreeMap<_, _> = ["content-type", "cf-aig-log-id", "x-request-id"]
            .into_iter()
            .map(|name| {
                (
                    name,
                    response
                        .headers()
                        .get(name)
                        .map(|value| value.to_str().unwrap().to_owned()),
                )
            })
            .collect();
        raw.push(json!({"id": id, "status": status, "headers": headers,
                        "body": response.bytes().await.unwrap().to_vec()}));
    }
    json!({"rows": rows, "binding": {"rows": raw}})
}

fn main() {
    let [plan, worker, proxy, ca]: [String; 4] = std::env::args()
        .skip(1)
        .collect::<Vec<_>>()
        .try_into()
        .expect("plan, worker address, proxy address and fixture CA");
    let plan = serde_json::from_slice(&std::fs::read(plan).unwrap()).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    println!(
        "{}",
        runtime.block_on(exercise(&plan, &worker, &proxy, &ca))
    );
}
