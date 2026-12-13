//! Observe the public builtin registry using unchanged catalog records and a loopback proxy.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use opi_ai::auth::{AuthProvenanceSource, Credential, CredentialStore};
use opi_ai::callbacks::RequestCallbacks;
use opi_ai::catalog::CatalogRecord;
use opi_ai::classifier::{ClassifierCall, ClassifierContext, ClassifierQuestion};
use opi_ai::http::{HttpClientBuilder, ProxyConfig, TlsOptions};
use opi_ai::images::{ImagesCall, ImagesContext, ImagesInput};
use opi_ai::provider::TransportPreference;
use opi_ai::providers::builtin_provider_profiles;
use opi_ai::providers::collection::{BuiltinOverrides, register_builtin};
use opi_ai::{ChatModelRecord, InMemoryCredentialStore, Models, SimpleOptions};
use serde::Deserialize;
use serde_json::{Value, json};

use super::fixtures::{OwnedRecordingContext, message_text, user_request};

const PROMPT: &str = "builtin route probe";
const TAG: &str = "x-opi-builtin-case";

#[derive(Deserialize)]
struct Case {
    id: String,
    provider: String,
    operation: String,
    model: String,
    env: BTreeMap<String, String>,
    token: Option<String>,
    #[serde(default)]
    omit_max_tokens: bool,
    cache_retention: Option<String>,
    #[serde(default)]
    refresh: bool,
    #[serde(default)]
    rust_omit_base: bool,
}

type Trace = Arc<Mutex<Vec<Value>>>;

fn callbacks(trace: &Trace) -> RequestCallbacks {
    let payload = trace.clone();
    let response = trace.clone();
    RequestCallbacks::new()
        .with_on_payload(Arc::new(move |value| {
            payload.lock().unwrap().push(json!(["payload", value]));
            Ok(None)
        }))
        .with_async_on_response(move |status, _headers| {
            let response = response.clone();
            async move {
                response.lock().unwrap().push(json!(["response", status]));
                Ok(())
            }
        })
}

fn context(case: &Case) -> Arc<OwnedRecordingContext> {
    let pairs = case
        .env
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect::<Vec<_>>();
    OwnedRecordingContext::new(&pairs)
}

async fn credentials(case: &Case) -> Arc<InMemoryCredentialStore> {
    let store = Arc::new(InMemoryCredentialStore::new());
    if let Some(token) = &case.token {
        store
            .write(
                &case.provider,
                &Credential::OAuthToken {
                    access: token.clone().into(),
                    refresh: "fixture-refresh".into(),
                    expires_at: Some(time::OffsetDateTime::now_utc() + Duration::from_secs(3600)),
                    base_url: None,
                    account_id: Some("fixture-account".into()),
                    client_id: None,
                    enterprise_domain: None,
                    available_model_ids: None,
                    available_classifier_model_ids: None,
                    scopes: None,
                },
            )
            .await
            .unwrap();
    }
    store
}

async fn observe(models: &Models, case: &Case) -> Value {
    let auth = match models.get_auth(&case.provider, Default::default()).await {
        Ok(Some(auth)) => {
            let source = match auth.provenance.source {
                AuthProvenanceSource::Environment { name } => name,
                AuthProvenanceSource::OAuth { .. } => "OAuth".into(),
                AuthProvenanceSource::AwsSigV4 { source } => format!("AWS access keys: {source:?}"),
                source => format!("{source:?}"),
            };
            json!({"configured": true, "source": source, "scheme": format!("{:?}", auth.scheme)})
        }
        Ok(None) => json!({"configured": false}),
        Err(error) => json!({"configured": false, "error": error.to_string()}),
    };
    let trace = Trace::default();
    let headers = vec![(TAG.into(), case.id.clone())];
    let (api, base, result) = match case.operation.as_str() {
        "chat" => {
            let mut info = models.get_model(&case.provider, &case.model).unwrap();
            let api = info.wire_api.to_string();
            let base = info.base_url.clone().unwrap_or_default();
            if case.rust_omit_base {
                info.base_url = None;
            }
            let mut request = user_request(&case.model, PROMPT);
            request.callbacks = callbacks(&trace);
            request.transport = TransportPreference::Sse;
            request.max_tokens = (!case.omit_max_tokens).then_some(96);
            if let Some(value) = case.env.get("PI_CACHE_RETENTION") {
                request = request.with_auth_env(BTreeMap::from([(
                    "PI_CACHE_RETENTION".into(),
                    value.clone().into(),
                )]));
            }
            if case.cache_retention.as_deref() == Some("none") {
                request.cache_retention = opi_ai::provider::CacheRetention::Disabled;
            }
            request.session_id = Some("fixture-session".into());
            request.extra_headers = headers;
            let result = match models
                .complete_simple(
                    ChatModelRecord::new(&case.provider, info),
                    request,
                    SimpleOptions::default(),
                )
                .await
            {
                Ok(message) => json!({
                    "provider": message.provider, "model": message.model, "ok": true,
                    "text": message_text(&message),
                }),
                Err(failure) => json!({
                    "provider": failure.message().provider, "model": failure.message().model,
                    "ok": false, "error": failure.cause().to_string(),
                }),
            };
            (api, base, result)
        }
        "classifier" => {
            let record = models
                .classifier_model(&case.provider, &case.model)
                .unwrap();
            let api = record.api.as_str().to_owned();
            let base = record.base_url.clone();
            let result = models
                .classify(
                    record,
                    ClassifierContext {
                        state: json!({"note": PROMPT}),
                        questions: [(
                            "ready".into(),
                            ClassifierQuestion::Bool {
                                instructions: "Ready?".into(),
                                true_criteria: "Yes.".into(),
                                false_criteria: "No.".into(),
                            },
                        )]
                        .into_iter()
                        .collect(),
                        images: None,
                    },
                    ClassifierCall {
                        extra_headers: headers,
                        callbacks: callbacks(&trace),
                        ..Default::default()
                    },
                )
                .await;
            let result = json!({
                "provider": result.provider, "model": result.model,
                "ok": result.error.is_none(), "size": result.answers.len(),
                "error": result.error_message,
            });
            (api, base, result)
        }
        "image" => {
            let record = models.image_model(&case.provider, &case.model).unwrap();
            let api = record.api.as_str().to_owned();
            let base = record.base_url.clone();
            let result = models
                .generate_images(
                    record,
                    ImagesContext {
                        input: vec![ImagesInput::Text {
                            text: PROMPT.into(),
                        }],
                    },
                    ImagesCall {
                        extra_headers: headers,
                        callbacks: callbacks(&trace),
                        ..Default::default()
                    },
                )
                .await;
            let result = json!({
                "provider": result.provider, "model": result.model,
                "ok": result.error.is_none(), "size": result.output.len(),
                "error": result.error_message,
            });
            (api, base, result)
        }
        operation => panic!("unknown fixture operation {operation}"),
    };
    json!({
        "id": case.id, "api": api, "baseUrl": base, "auth": auth, "result": result,
        "trace": *trace.lock().unwrap(),
    })
}

fn route_inventory(models: &Models, provider: &str) -> Vec<Value> {
    let mut routes = BTreeMap::new();
    for record in models.get_all_models(Some(provider)) {
        let operation = record.operation().as_str();
        let (api, base) = match record {
            CatalogRecord::Chat(model) => (
                model.wire_api.to_string(),
                model.base_url.unwrap_or_default(),
            ),
            CatalogRecord::Image(model) => (model.api.as_str().to_owned(), model.base_url),
            CatalogRecord::Classifier(model) => (model.api.as_str().to_owned(), model.base_url),
        };
        *routes.entry((operation, api, base)).or_insert(0) += 1;
    }
    routes
        .into_iter()
        .map(|((operation, api, base), count)| {
            json!({
                "operation": operation, "api": api, "baseUrl": base, "count": count,
            })
        })
        .collect()
}

#[tokio::test]
#[ignore = "run by the paired builtin routes replay"]
async fn observe_builtin_routes() {
    let proxy = std::env::var("OPI_BUILTIN_PROXY").unwrap();
    let address = url::Url::parse(&proxy).unwrap();
    assert_eq!(address.scheme(), "http");
    assert_eq!(address.host_str(), Some("127.0.0.1"));
    let ca = std::fs::read(std::env::var_os("OPI_BUILTIN_CA").unwrap()).unwrap();
    let client = Arc::new(
        HttpClientBuilder::new()
            .proxy(ProxyConfig {
                url: Some(proxy),
                no_proxy: None,
            })
            .tls(TlsOptions::new().with_extra_roots_pem(&ca).unwrap())
            .build()
            .unwrap(),
    );
    let cases: Vec<Case> = serde_json::from_slice(
        &std::fs::read(std::env::var_os("OPI_BUILTIN_CASES").unwrap()).unwrap(),
    )
    .unwrap();
    let mut rows = Vec::with_capacity(cases.len());
    for case in &cases {
        let mut models = Models::new();
        let store = credentials(case).await;
        models.set_credential_store(store.clone());
        let env = context(case);
        let reads = store.read_count();
        let report = register_builtin(
            &mut models,
            env.clone(),
            client.clone(),
            &BuiltinOverrides::default(),
        )
        .unwrap();
        assert_eq!(env.read_count(), 0, "constructor looked up environment");
        assert_eq!(store.read_count(), reads, "constructor read store");
        if case.refresh {
            let result = models
                .refresh(opi_ai::ModelsRefreshOptions {
                    providers: Some([case.provider.clone()].into_iter().collect()),
                    ..Default::default()
                })
                .await
                .unwrap();
            assert_eq!(
                result.find(&case.provider).unwrap().outcome,
                opi_ai::RefreshOutcome::Published { models: 1 },
            );
        }
        if rows.is_empty() {
            let profiles = builtin_provider_profiles()
                .iter()
                .map(|profile| {
                    json!({
                        "id": profile.id, "name": profile.name, "baseUrl": profile.base_url,
                        "apiKeyEnv": profile.api_key_env, "oauth": profile.oauth,
                        "endpointKind": format!("{:?}", profile.endpoint),
                    "routes": route_inventory(&models, profile.id),
                    })
                })
                .collect::<Vec<_>>();
            println!(
                "BUILTIN_INVENTORY {}",
                json!({
                    "providers": models.provider_ids(), "profiles": profiles,
                    "registeredChat": report.registered, "skippedChat": report.skipped,
                    "classifierApis": report.classifier_apis, "imageApis": report.image_apis,
                    "telemetryTracing": cfg!(feature = "telemetry-tracing"),
                })
            );
        }
        rows.push(observe(&models, case).await);
    }
    println!("BUILTIN_ROWS {}", json!(rows));
}
