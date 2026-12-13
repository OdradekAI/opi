use super::*;
use crate::config::OpiConfig;
use crate::credential_store::{FakeKeyringBackend, KeychainCredentialStore};
use crate::provider_factory::{
    build_listing_with_radius, build_provider_bundle, configured_remote_catalog_providers,
};
use opi_ai::CredentialStore;
use serde::Deserialize;
use sha2::{Digest, Sha256};

#[path = "copilot_replay.rs"]
mod copilot;

fn chat(id: &str, name: &str) -> Value {
    json!({
        "id": id, "name": name, "provider": "openai", "api": "openai-responses",
        "input": ["text", "image"], "baseUrl": "https://source.invalid/v1", "reasoning": false,
        "contextWindow": 16384, "maxTokens": 1024,
        "cost": {"input": 1, "output": 2, "cacheRead": 0.25, "cacheWrite": 0.5},
    })
}

#[test]
fn overlay_replaces_metadata_and_keeps_the_product_route() {
    let mut replacement = chat("gpt-5.2", "Catalog name");
    replacement["headers"] = json!({"X-Shard-Header": "remote"});
    let mut alternate = chat("gpt-5.2-pro", "Catalog protocol change");
    alternate["api"] = json!("openai-completions");
    let records = decode_shard(
        "openai",
        json!([
            replacement,
            alternate,
            chat("fixture-chat", "Catalog addition")
        ]),
    )
    .unwrap();
    let mut baseline = opi_ai::providers::openai_responses::model_catalog();
    for model in &mut baseline {
        model.base_url = Some("https://configured.invalid/region".into());
        model.headers = vec![("x-local".into(), Some("local".into()))];
    }
    let saved = ModelsStoreEntry {
        models: records,
        last_modified: Some(BUILTIN_GENERATED_AT + 1),
        ..Default::default()
    };
    let catalogs = HashMap::from([("openai".into(), saved)]);
    let models = overlay_chat("openai", &baseline, &catalogs).unwrap();
    assert_eq!(models.len(), baseline.len() + 1);
    assert_eq!(
        models.iter().find(|model| model.id == "gpt-5.2-pro"),
        baseline.iter().find(|model| model.id == "gpt-5.2-pro")
    );
    for (id, name) in [
        ("gpt-5.2", "Catalog name"),
        ("fixture-chat", "Catalog addition"),
    ] {
        let model = models.iter().find(|model| model.id == id).unwrap();
        assert_eq!(model.display_name, name);
        assert_eq!(model.capabilities.context_window, 16384);
        assert!(model.capabilities.supports_streaming);
        assert_eq!(
            model.base_url.as_deref(),
            Some("https://configured.invalid/region")
        );
        assert_eq!(model.headers, [("x-local".into(), Some("local".into()))]);
    }
}

#[tokio::test]
async fn independent_writer_cannot_overrun_locked_cache() {
    let dir = tempfile::tempdir().unwrap();
    let locked = std::fs::File::create(dir.path().join("remote-models.lock")).unwrap();
    FileExt::try_lock(&locked).unwrap();
    let refresh = RemoteCatalog::new(Url::parse("http://127.0.0.1:1").unwrap()).unwrap();
    let result = refresh
        .refresh(
            dir.path(),
            &["openai".into()],
            true,
            &CancellationToken::new(),
        )
        .await;
    assert!(matches!(result, Err(RefreshError::Busy)));
    assert!(!dir.path().join(CACHE_FILE).exists());
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Fixture {
    origin: String,
    providers: Vec<String>,
    oauth: Vec<String>,
    baseline_id: String,
    seed: Option<Value>,
    steps: Vec<Step>,
}

#[derive(Deserialize)]
struct Step {
    name: String,
    op: String,
}

fn model_projection(model: &ModelInfo) -> Value {
    json!({
        "id": model.id, "type": "chat", "name": model.display_name, "api": model.wire_api.as_str(),
        "context": model.capabilities.context_window, "max": model.capabilities.max_output_tokens,
        "cost": model.pricing.as_ref().map(|price| [price.base.input_cost_per_mtok,
            price.base.output_cost_per_mtok, price.base.cache_read_cost_per_mtok, price.base.cache_write_cost_per_mtok]),
    })
}

fn stored_projection(entry: &ModelsStoreEntry) -> Value {
    json!({
        "checked": entry.checked_at.is_some(),
        "lastModified": entry.last_modified,
        "etag": entry.etag,
        "models": entry.models.iter().map(|model| match model {
            CatalogRecord::Chat(model) => model_projection(model),
            CatalogRecord::Image(model) => json!({
                "id": model.id, "type": "image", "name": model.name, "api": model.api.as_str(),
            }),
            CatalogRecord::Classifier(model) => json!({
                "id": model.id, "type": "classifier", "name": model.name, "api": model.api.as_str(),
                "context": model.context_window,
            }),
        }).collect::<Vec<_>>(),
    })
}

fn hash_cache(dir: &Path) -> Option<String> {
    std::fs::read(dir.join(CACHE_FILE))
        .ok()
        .map(|data| format!("{:x}", Sha256::digest(data)))
}

/// Run the product's configured-provider gate, catalog controller and offline
/// listing for each input step. The Python peer scripts actual HTTP responses.
#[tokio::test]
#[ignore = "requires a loopback fixture and writes external differential evidence"]
async fn observe_remote_catalog() {
    let dir = std::path::PathBuf::from(std::env::var_os("OPI_REMOTE_CATALOG_REPLAY").unwrap());
    assert!(dir.is_absolute());
    let fixture: Fixture =
        serde_json::from_slice(&std::fs::read(dir.join("input.json")).unwrap()).unwrap();
    let origin = Url::parse(&fixture.origin).unwrap();
    assert_eq!(origin.host_str(), Some("127.0.0.1"));
    let mut config = OpiConfig::default();
    config.providers.openai.api_key_env = "OPI_FIXTURE_OPENAI_KEY".into();
    config.providers.anthropic.api_key_env = "OPI_FIXTURE_ANTHROPIC_KEY".into();

    let store = KeychainCredentialStore::new(Box::new(FakeKeyringBackend::new()), dir.clone());
    for provider in &fixture.oauth {
        store
            .write(
                provider,
                &opi_ai::Credential::OAuthToken {
                    access: "synthetic-expired-access".into(),
                    refresh: "synthetic-refresh".into(),
                    expires_at: Some(OffsetDateTime::UNIX_EPOCH),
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
    }
    let config_present = configured_remote_catalog_providers(&config, &store).await;
    let selected: Vec<_> = fixture
        .providers
        .iter()
        .filter(|id| config_present.contains(id))
        .cloned()
        .collect();
    if let Some(seed) = fixture.seed {
        let store = ModelsStore::open(dir.join(CACHE_FILE)).unwrap();
        store
            .begin()
            .commit(opi_ai::catalog::decode_document(&json!({"providers":seed})).unwrap())
            .await
            .unwrap();
    }
    let client = RemoteCatalog::new(origin).unwrap();
    let mut trace = Vec::new();
    for step in fixture.steps {
        let before = hash_cache(&dir);
        let mut report = RefreshReport::default();
        if step.op != "offline" {
            let token = CancellationToken::new();
            let waiter = (step.op == "cancel").then(|| {
                let marker = dir.join(format!("{}.ready", step.name));
                let token = token.clone();
                tokio::spawn(async move {
                    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
                    while !marker.is_file() {
                        assert!(
                            tokio::time::Instant::now() < deadline,
                            "catalog response did not start"
                        );
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    token.cancel();
                })
            });
            report = client
                .refresh(&dir, &selected, step.op != "normal", &token)
                .await
                .unwrap();
            if let Some(waiter) = waiter {
                waiter.await.unwrap();
            }
        }
        let catalogs = read(&dir).unwrap();
        let (list, diagnostics) = build_listing_with_radius(
            &config,
            dir.clone(),
            Box::new(|| Box::new(FakeKeyringBackend::new())),
        )
        .await
        .unwrap();
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        let provider = &fixture.providers[0];
        let chat: BTreeMap<_, _> = list
            .get_models(Some(provider))
            .iter()
            .filter(|model| model.id.starts_with("fixture-") || model.id == fixture.baseline_id)
            .map(|model| (model.id.clone(), model_projection(model)))
            .collect();
        let stored: BTreeMap<_, _> = catalogs
            .iter()
            .map(|(provider, entry)| (provider, stored_projection(entry)))
            .collect();
        let visible: BTreeMap<_, _> = catalogs
            .iter()
            .filter(|(_, entry)| visible(entry))
            .map(|(provider, entry)| (provider, stored_projection(entry)["models"].clone()))
            .collect();
        trace.push(
            json!({"name":step.name,"cancelled":report.cancelled,"errors":report.errors,
            "changed":before != hash_cache(&dir),"stored":stored,"visible":visible,"chat":chat}),
        );
    }
    std::fs::write(
        dir.join("result.json"),
        serde_json::to_vec_pretty(&json!({"configured":selected,"steps":trace})).unwrap(),
    )
    .unwrap();
}

#[tokio::test]
async fn cold_bundle_and_model_list_see_the_same_saved_model() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = OpiConfig::default();
    config.defaults.model = "openai-codex:fixture-model".into();
    let mut new_model = chat("fixture-model", "Downloaded model");
    new_model["api"] = json!("openai-codex-responses");
    let entry = ModelsStoreEntry {
        models: decode_shard("openai-codex", json!([new_model])).unwrap(),
        last_modified: Some(BUILTIN_GENERATED_AT + 1000),
        ..Default::default()
    };
    let store = ModelsStore::open(dir.path().join(CACHE_FILE)).unwrap();
    store
        .begin()
        .commit(HashMap::from([("openai-codex".into(), entry)]))
        .await
        .unwrap();
    let backend = || -> crate::credential_store::KeyringBackendFactory {
        Box::new(|| Box::new(FakeKeyringBackend::new()))
    };
    let bundle = build_provider_bundle(&config, dir.path().to_owned(), backend())
        .await
        .unwrap();
    assert_eq!(
        bundle
            .provider
            .models()
            .iter()
            .find(|model| model.id == "fixture-model")
            .unwrap()
            .display_name,
        "Downloaded model"
    );
    let (list, _) = build_listing_with_radius(&config, dir.path().to_owned(), backend())
        .await
        .unwrap();
    assert_eq!(
        list.get_model("openai-codex", "fixture-model")
            .unwrap()
            .display_name,
        "Downloaded model"
    );
}
