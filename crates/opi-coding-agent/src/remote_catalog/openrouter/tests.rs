use super::*;
use crate::config::OpiConfig;
use crate::credential_store::{FakeKeyringBackend, KeychainCredentialStore, KeyringBackendFactory};
use crate::provider_factory::{
    build_harness_collection, build_listing_with_radius, build_provider_bundle,
    refresh_model_catalogs_with,
};
use futures_util::StreamExt;
use opi_ai::message::{AssistantContent, InputContent, Message, UserMessage};
use opi_ai::provider::Request;
use opi_ai::{ChatModelRecord, Credential, CredentialStore, Models};
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::Duration;

const ENV_KEY: &str = "OPI_OPENROUTER_FIXTURE_KEY";

fn fixture_key(account: &str) -> SecretString {
    format!("synthetic-openrouter-{account}").into()
}

#[test]
fn account_scope_is_key_and_endpoint_specific() {
    let root = Path::new("test-root");
    let account = |base, key| OpenRouterAccount::new(Some(base), fixture_key(key)).path(root);
    let original = account("https://openrouter.ai/api", "a");
    assert_eq!(original, account("https://openrouter.ai/api/v1///", "a"));
    assert_ne!(original, account("https://openrouter.ai/api", "b"));
    assert_ne!(original, account("https://us.openrouter.ai/api", "a"));
    assert!(!original.to_string_lossy().contains("synthetic-openrouter-"));
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Fixture {
    origin: String,
    steps: Vec<Step>,
    env_account: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Step {
    name: String,
    op: String,
    account: Option<String>,
    endpoint: String,
    #[serde(default)]
    send: Vec<String>,
    #[serde(default)]
    reuse: bool,
}

fn backend_factory(backend: &FakeKeyringBackend) -> KeyringBackendFactory {
    let backend = backend.clone();
    Box::new(move || Box::new(backend))
}

fn model_info(model: &ModelInfo) -> Value {
    let rates = |rate: &opi_ai::types::usage::Pricing| {
        [
            rate.input_cost_per_mtok,
            rate.output_cost_per_mtok,
            rate.cache_read_cost_per_mtok,
            rate.cache_write_cost_per_mtok,
        ]
    };
    json!({
        "id": model.id, "api": model.wire_api.as_str(), "context": model.capabilities.context_window,
        "max": model.capabilities.max_output_tokens,
        "cost": model.pricing.as_ref().map(|price| rates(&price.base)),
        "tiers": model.pricing.as_ref().into_iter().flat_map(|price| &price.tiers)
            .map(|tier| json!([tier.input_tokens_above, rates(&tier.pricing)])).collect::<Vec<_>>(),
    })
}

fn project_models(models: Vec<ModelInfo>) -> Vec<Value> {
    let mut models = models;
    models.sort_by(|left, right| left.id.cmp(&right.id));
    models.iter().map(model_info).collect()
}

fn snapshot(account: Option<&OpenRouterAccount>, dir: &Path) -> (Option<String>, Value) {
    let Some(account) = account else {
        return (None, Value::Null);
    };
    let path = account.path(dir);
    let Ok(bytes) = std::fs::read(&path) else {
        return (None, Value::Null);
    };
    assert!(!String::from_utf8_lossy(&bytes).contains("synthetic-openrouter-"));
    let models = ModelsStore::open(path)
        .unwrap()
        .snapshot()
        .catalogs
        .remove(ID)
        .unwrap();
    assert!(models.checked_at.is_some());
    assert!(models.etag.is_none() && models.last_modified.is_none());
    let mut image = Vec::new();
    let mut classifier = Vec::new();
    let mut chat = Vec::new();
    for record in models.models {
        match record {
            CatalogRecord::Chat(model) => chat.push(*model),
            CatalogRecord::Image(model) => image.push([model.id, model.api.as_str().to_owned()]),
            CatalogRecord::Classifier(model) => {
                classifier.push([model.id, model.api.as_str().to_owned()])
            }
        }
    }
    image.sort_unstable();
    classifier.sort_unstable();
    (
        Some(hex::encode(Sha256::digest(bytes))),
        json!({"chat": project_models(chat), "image": image, "classifier": classifier}),
    )
}

async fn send(models: &Models, id: &str) -> Value {
    let model = models
        .get_model(ID, id)
        .expect("fixture model appears in product registry");
    let request = Request {
        projection: Default::default(),
        transport: Default::default(),
        model: id.into(),
        context: opi_ai::transcript::normalize_context(opi_ai::transcript::Context {
            messages: vec![Message::User(UserMessage {
                timestamp_ms: 0,
                content: vec![InputContent::Text {
                    text: "Check the OpenRouter catalog".into(),
                }],
            })],
            ..Default::default()
        })
        .unwrap(),
        max_tokens: None,
        temperature: None,
        sampling_params: Default::default(),
        thinking: Default::default(),
        stop_sequences: vec![],
        metadata: None,
        cancel: CancellationToken::new(),
        timeout: Some(Duration::from_secs(5)),
        extra_headers: vec![],
        cache_retention: Default::default(),
        session_id: None,
        telemetry_context: None,
        callbacks: Default::default(),
    };
    let mut call =
        models.stream_simple(ChatModelRecord::new(ID, model), request, Default::default());
    let mut events = Vec::new();
    while let Some(event) = call.next().await {
        match event {
            Ok(event) => events.push(serde_json::to_value(event).unwrap()["type"].clone()),
            Err(_) => events.push(json!("error")),
        }
    }
    match call.result().await {
        Ok(message) => {
            let text: String = message
                .content
                .iter()
                .filter_map(|part| match part {
                    AssistantContent::Text { text, .. } => Some(text.as_str()),
                    _ => None,
                })
                .collect();
            let usage = &message.usage;
            json!({"id": message.model, "events": events, "text": text,
                "tokens": [usage.input_tokens, usage.output_tokens], "cost": usage.cost.total_cost()})
        }
        Err(error) => json!({"id": id, "events": events, "error": error.cause().to_string()}),
    }
}

/// Observe the production refresh core, offline listing and actual session routes.
#[tokio::test]
#[ignore = "requires a loopback fixture and writes external differential evidence"]
async fn observe_openrouter_catalog() {
    let dir = PathBuf::from(std::env::var_os("OPI_OPENROUTER_CATALOG_REPLAY").unwrap());
    assert!(dir.is_absolute());
    let fixture: Fixture =
        serde_json::from_slice(&std::fs::read(dir.join("input.json")).unwrap()).unwrap();
    let origin = reqwest::Url::parse(&fixture.origin).unwrap();
    assert_eq!(origin.host_str(), Some("127.0.0.1"));
    let remote = RemoteCatalog::new(origin).unwrap();
    let backend = FakeKeyringBackend::new();
    let store = KeychainCredentialStore::new(Box::new(backend.clone()), dir.clone());
    let mut config = OpiConfig::default();
    config.defaults.model = "openrouter:openai/gpt-4o".into();
    config.providers.openrouter.api_key_env = ENV_KEY.into();
    config.providers.openrouter.referer = Some("https://fixture.invalid/opi".into());
    let mut previous: Option<Arc<Models>> = None;
    let mut steps = Vec::new();
    for step in fixture.steps {
        let endpoint = format!("{}/{}", fixture.origin, step.endpoint);
        config.providers.openrouter.base_url = Some(endpoint.clone());
        match step.account.as_deref() {
            Some("oauth") => store
                .write(
                    ID,
                    &Credential::OAuthToken {
                        access: fixture_key("oauth"),
                        refresh: "synthetic-unused-refresh".into(),
                        expires_at: Some(time::OffsetDateTime::UNIX_EPOCH),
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
                .unwrap(),
            Some(account) => store
                .write(ID, &Credential::ApiKey(fixture_key(account).into()))
                .await
                .unwrap(),
            None => store.delete(ID).await.unwrap(),
        }
        let account = step
            .account
            .as_deref()
            .or(fixture.env_account.as_deref())
            .map(|account| OpenRouterAccount::new(Some(&endpoint), fixture_key(account)));
        let (before, _) = snapshot(account.as_ref(), &dir);
        let token = CancellationToken::new();
        let waiter = (step.op == "cancel").then(|| {
            let marker = dir.join(format!("{}.ready", step.name));
            let token = token.clone();
            tokio::spawn(async move {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(7);
                while !marker.is_file() {
                    assert!(
                        tokio::time::Instant::now() < deadline,
                        "account response did not start"
                    );
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                token.cancel();
            })
        });
        let error = if step.op == "offline" {
            None
        } else {
            refresh_model_catalogs_with(
                &config,
                &dir,
                backend_factory(&backend),
                step.op == "force",
                &token,
                &remote,
            )
            .await
            .err()
        };
        if let Some(waiter) = waiter {
            waiter.await.unwrap();
        }
        let (after, stored) = snapshot(account.as_ref(), &dir);
        let (list, diagnostics) =
            build_listing_with_radius(&config, dir.clone(), backend_factory(&backend))
                .await
                .unwrap();
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        let listed = list
            .get_available(Some(ID))
            .await
            .unwrap()
            .into_iter()
            .map(|(_, model)| model)
            .collect();
        let bundle = build_provider_bundle(&config, dir.clone(), backend_factory(&backend))
            .await
            .unwrap();
        assert!(bundle.diagnostics.is_empty(), "{:?}", bundle.diagnostics);
        let mut routes = bundle.extra_routes;
        routes.push((bundle.provider, bundle.auth_resolver));
        let models = build_harness_collection(routes, vec![], vec![], ID, Some(bundle.store));
        let mut sends = Vec::new();
        for id in step.send {
            let registry = if step.reuse {
                previous.as_ref().expect("previous session")
            } else {
                &models
            };
            sends.push(send(registry, &id).await);
        }
        steps.push(json!({"name": step.name, "changed": before != after,
            "cancelled": token.is_cancelled(), "error": error, "stored": stored,
            "listed": project_models(listed), "session": project_models(models.get_models(Some(ID))), "sends": sends}));
        previous = Some(models);
    }
    std::fs::write(
        dir.join("result.json"),
        serde_json::to_vec_pretty(&steps).unwrap(),
    )
    .unwrap();
}
