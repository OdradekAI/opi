//! Release consumer of the public Vertex built-in and ADC owner.
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt as _;
use opi_ai::auth::adc::native::{
    AdcAuthSelection, AdcNativeOwner, ReqwestAdcTransport, SystemAdcClock,
};
use opi_ai::auth::{
    ApiKeyCredential, AuthContext, AuthContextError, AuthEnv, Credential, CredentialStore,
    InMemoryCredentialStore,
};
use opi_ai::callbacks::{CallbackError, RequestCallbacks};
use opi_ai::http::{HttpClient, HttpClientBuilder, ProxyConfig, TlsOptions};
use opi_ai::message::{AssistantContent, AssistantMessage, InputContent, Message, UserMessage};
use opi_ai::provider::{CacheRetention, Request};
use opi_ai::providers::collection::{BuiltinOverrides, register_builtin};
use opi_ai::stream::AssistantStreamEvent;
use opi_ai::transcript::{Context, normalize_context};
use opi_ai::{ChatModelRecord, Models, SimpleOptions};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

const PROVIDER: &str = "google-vertex";

struct FixtureContext(BTreeMap<String, String>);

impl AuthContext for FixtureContext {
    fn env(&self, name: &str) -> Result<Option<String>, AuthContextError> {
        Ok(self.0.get(name).cloned())
    }

    fn file_exists(&self, path: &str) -> Result<bool, AuthContextError> {
        Ok(std::path::Path::new(path).try_exists().unwrap())
    }
}

#[derive(Clone)]
struct Peer {
    client: Arc<HttpClient>,
    base: String,
}

impl Peer {
    async fn mark(&self, action: &str) -> Result<(), CallbackError> {
        let response = self
            .client
            .client()
            .get(format!("{}/{action}", self.base))
            .timeout(Duration::from_secs(8))
            .send()
            .await
            .map_err(|error| CallbackError::new(error.to_string()))?;
        if response.status().as_u16() != 204 {
            return Err(CallbackError::new(format!(
                "Unexpected control status for {action}"
            )));
        }
        Ok(())
    }
}

fn pairs(value: &Value) -> impl Iterator<Item = (&String, &str)> {
    value
        .as_object()
        .into_iter()
        .flatten()
        .map(|(name, value)| (name, value.as_str().unwrap()))
}

fn scoped(value: &Value) -> AuthEnv {
    pairs(value)
        .map(|(name, value)| (name.clone(), value.to_owned().into()))
        .collect()
}

fn terminal(message: &AssistantMessage, events: &[&str]) -> Value {
    let text: String = message
        .content
        .iter()
        .filter_map(|part| match part {
            AssistantContent::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    json!({
        "events": events,
        "stop": message.stop_reason,
        "rawStop": message.raw_stop_reason,
        "text": text,
        "usage": [message.usage.input_tokens, message.usage.output_tokens, message.usage.total_tokens],
        "error": message.error_message,
    })
}

async fn dispatch(
    models: &Models,
    record: &ChatModelRecord,
    step: &Value,
    max_tokens: u64,
    peer: &Peer,
    mode: &str,
) -> Value {
    let cancel = CancellationToken::new();
    let callbacks = RequestCallbacks::new()
        .with_async_on_payload({
            let peer = peer.clone();
            let cancel = cancel.clone();
            let mode = mode.to_owned();
            move |_| {
                let peer = peer.clone();
                let cancel = cancel.clone();
                let mode = mode.clone();
                async move {
                    peer.mark("payload").await?;
                    if mode == "payload-reject" {
                        return Err(CallbackError::new("fixture payload rejected"));
                    }
                    if mode == "payload" {
                        peer.mark("cancel").await?;
                        cancel.cancel();
                    }
                    Ok(None)
                }
            }
        })
        .with_async_on_response({
            let peer = peer.clone();
            move |status, _| {
                let peer = peer.clone();
                async move { peer.mark(&format!("http-{status}")).await }
            }
        })
        .with_async_on_raw({
            let peer = peer.clone();
            move |event| {
                let peer = peer.clone();
                async move {
                    let mark = if event["candidates"][0]["finishReason"].is_string() {
                        "raw-finish"
                    } else {
                        "raw-content"
                    };
                    peer.mark(mark).await
                }
            }
        });
    let mut request = Request {
        model: format!("{PROVIDER}:{}", record.info().id),
        context: normalize_context(Context {
            messages: vec![Message::User(UserMessage {
                content: vec![InputContent::Text {
                    text: "vertex credentials fixture".into(),
                }],
                timestamp_ms: 0,
            })],
            ..Default::default()
        })
        .unwrap(),
        projection: Default::default(),
        max_tokens: Some(max_tokens),
        temperature: None,
        sampling_params: None,
        thinking: Default::default(),
        stop_sequences: vec![],
        metadata: None,
        cancel: cancel.clone(),
        timeout: Some(Duration::from_secs(8)),
        extra_headers: vec![("x-fixture-case".into(), step["id"].as_str().unwrap().into())],
        cache_retention: CacheRetention::Disabled,
        session_id: Some(step["id"].as_str().unwrap().into()),
        callbacks,
        telemetry_context: None,
        transport: Default::default(),
    }
    .with_auth_env(scoped(&step["env"]));
    if let Some(key) = step["key"].as_str() {
        request = request.with_auth_api_key(key.to_owned().into());
    }
    if mode == "before" {
        peer.mark("cancel").await.unwrap();
        cancel.cancel();
    }
    let mut call = models.stream_simple(record.clone(), request, SimpleOptions::default());
    let release = if mode == "exchange" {
        let peer = peer.clone();
        let cancel = cancel.clone();
        Some(tokio::spawn(async move {
            peer.mark("wait-held").await.unwrap();
            peer.mark("cancel").await.unwrap();
            cancel.cancel();
        }))
    } else {
        None
    };
    let mut events = Vec::new();
    let mut cause = None;
    while let Some(event) = call.next().await {
        let event = match event {
            Ok(AssistantStreamEvent::Start { .. }) => "start",
            Ok(AssistantStreamEvent::TextStart { .. }) => "text_start",
            Ok(AssistantStreamEvent::TextDelta { .. }) => "text_delta",
            Ok(AssistantStreamEvent::TextEnd { .. }) => "text_end",
            Ok(AssistantStreamEvent::Done { .. }) => "done",
            Err(error) => {
                cause = Some(opi_ai::errors::extract_diagnostic_error(error.cause()));
                "error"
            }
            other => panic!("unexpected fixture event {other:?}"),
        };
        events.push(event);
        if mode == "model" && event == "text_delta" {
            peer.mark("cancel").await.unwrap();
            cancel.cancel();
        }
    }
    let result = call.result_after_cleanup().await;
    if let Some(release) = release {
        release.await.unwrap();
    }
    peer.mark("terminal").await.unwrap();
    if mode == "exchange" && step["isolated_ca"] == true {
        // Release a rotating exchange only after the cancelled waiter returns.
        // The ADC owner still has to receive and commit the replacement.
        peer.mark("release").await.unwrap();
    }
    if matches!(mode, "model" | "exchange") {
        peer.mark("settled").await.unwrap();
    }
    let mut report = terminal(
        result.as_ref().unwrap_or_else(|failure| failure.message()),
        &events,
    );
    if let Some(cause) = cause {
        report["cause"] = json!(cause);
    }
    report
}

async fn observe(
    step: &Value,
    plan: &Value,
    model_client: Arc<HttpClient>,
    control_client: Arc<HttpClient>,
    origin: &str,
    proxy: &str,
    ca: &[u8],
) -> Value {
    let id = step["id"].as_str().unwrap();
    let peer = Peer {
        client: control_client,
        base: format!("{origin}/control/rust/{id}"),
    };
    let mut context: BTreeMap<_, _> = pairs(&step["host"])
        .map(|(key, value)| (key.clone(), value.to_owned()))
        .collect();
    context.insert("HOME".into(), step["home"].as_str().unwrap().into());
    context.insert("APPDATA".into(), step["appdata"].as_str().unwrap().into());
    let store = Arc::new(InMemoryCredentialStore::new());
    let stored = &step["stored"];
    if stored["oauth"] == true {
        store
            .write(
                PROVIDER,
                &Credential::OAuthToken {
                    access: "fixture-oauth".to_owned().into(),
                    refresh: "fixture-refresh".to_owned().into(),
                    expires_at: None,
                    base_url: None,
                    account_id: None,
                    client_id: None,
                    enterprise_domain: None,
                    available_model_ids: None,
                    available_classifier_model_ids: None,
                    scopes: None,
                },
            )
            .await
            .unwrap();
    } else if stored["key"].is_string() || stored["env"].is_object() {
        store
            .write(
                PROVIDER,
                &Credential::ApiKey(ApiKeyCredential::new(
                    stored["key"].as_str().map(|value| value.to_owned().into()),
                    scoped(&stored["env"]),
                )),
            )
            .await
            .unwrap();
    }
    let mut models = Models::new();
    models.set_credential_store(store.clone());
    let mut overrides = BuiltinOverrides::default();
    overrides.vertex_auth.base_url = step["base"].as_str().map(str::to_owned);
    let registration = &step["registration"];
    overrides.vertex_auth.project = registration["project"].as_str().map(str::to_owned);
    overrides.vertex_auth.location = registration["location"].as_str().map(str::to_owned);
    overrides.vertex_project = registration["legacyProject"].as_str().map(str::to_owned);
    overrides.vertex_location = registration["legacyLocation"].as_str().map(str::to_owned);
    if step["isolated_ca"] == true {
        // The local canonical OAuth server has its own synthetic CA.
        overrides.vertex_auth.adc = Some(AdcNativeOwner::new(
            AdcAuthSelection::Auto,
            Arc::new(ReqwestAdcTransport::with_extra_roots_pem(ca, Some(proxy)).unwrap()),
            Arc::new(SystemAdcClock),
        ));
    }
    register_builtin(
        &mut models,
        Arc::new(FixtureContext(context)),
        model_client,
        &overrides,
    )
    .unwrap();
    let mut model = models
        .get_model(PROVIDER, plan["model"].as_str().unwrap())
        .expect("builtin model")
        .clone();
    if let Some(id) = step["model"].as_str() {
        model.id = id.to_owned();
    }
    let record = ChatModelRecord::new(PROVIDER, model);
    peer.mark("begin").await.unwrap();
    let check = models.check_auth(PROVIDER).await;
    let ready = matches!(&check, Ok(Some(_)));
    let check_error = check.err().map(|error| error.to_string());
    peer.mark("checked").await.unwrap();
    let lookup = if step["lookup"] == true {
        let resolved = models
            .get_chat_auth(
                PROVIDER,
                Some(record.info()),
                &AuthEnv::new(),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        peer.mark("lookup").await.unwrap();
        resolved.map(|resolution| {
            let auth = resolution.auth();
            json!({ "ready": true, "scheme": format!("{:?}", auth.scheme), "base": auth.base_url })
        })
    } else {
        None
    };
    let max_tokens = plan["maxTokens"].as_u64().unwrap();
    let first = dispatch(
        &models,
        &record,
        step,
        max_tokens,
        &peer,
        step["cancel"].as_str().unwrap_or(""),
    )
    .await;
    let reopened = if step["reopen"] == true {
        if step["isolated_ca"] == true {
            tokio::time::timeout(Duration::from_secs(5), store.mutation_barrier().wait())
                .await
                .unwrap();
            peer.mark("rotation-ack").await.unwrap();
        }
        models.cleanup_session_resources(Some(id)).await.unwrap();
        peer.mark("cleanup").await.unwrap();
        Some(dispatch(&models, &record, step, max_tokens, &peer, "").await)
    } else {
        None
    };
    peer.mark("end").await.unwrap();
    json!({ "ready": ready, "checkError": check_error, "lookup": lookup,
             "reads": store.read_count(), "first": first, "reopened": reopened })
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    assert_eq!(args.len(), 5);
    let plan: Value = serde_json::from_slice(&std::fs::read(&args[1]).unwrap()).unwrap();
    let ca = std::fs::read(&args[4]).unwrap();
    let model_client = Arc::new(
        HttpClientBuilder::new()
            .tls(TlsOptions::new().with_extra_roots_pem(&ca).unwrap())
            .proxy(ProxyConfig {
                url: Some(args[3].clone()),
                no_proxy: None,
            })
            .build()
            .unwrap(),
    );
    let control_client = Arc::new(HttpClient::new());
    let mut output = serde_json::Map::new();
    for step in plan["cases"].as_array().unwrap() {
        output.insert(
            step["id"].as_str().unwrap().to_owned(),
            observe(
                step,
                &plan,
                model_client.clone(),
                control_client.clone(),
                &args[2],
                &args[3],
                &ca,
            )
            .await,
        );
    }
    println!("VERTEX_TRACE {}", Value::Object(output));
}
