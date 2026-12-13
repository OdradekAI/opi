use super::*;
use crate::credential_store::KeyringBackendFactory;
use crate::github_copilot::PROVIDER_ID;
use crate::harness::CodingHarness;
use crate::policy::ToolSelection;
use crate::project_trust::TrustDecision;
use crate::provider_factory::{build_harness_collection, refresh_model_catalogs_with};
use futures_util::StreamExt;
use opi_ai::classifier::{
    ClassifierAnswer, ClassifierCall, ClassifierContext, ClassifierQuestion, ClassifierStopReason,
};
use opi_ai::message::{AssistantContent, InputContent, Message, UserMessage};
use opi_ai::provider::Request;
use opi_ai::providers::collection::{BuiltinOverrides, register_builtin};
use opi_ai::transcript::{Context, normalize_context};
use opi_ai::{ChatModelRecord, Credential, Models, ModelsRefreshOptions, RequestCallbacks};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

const PROMPT: &str = "Check the Copilot catalog";
const STARTUP: &str = "github-copilot:gpt-6.1-sol";

#[derive(Deserialize)]
struct CopilotFixture {
    origin: String,
    accounts: HashMap<String, Account>,
    steps: Vec<CopilotStep>,
}

#[derive(Deserialize)]
struct Account {
    chat: Option<Vec<String>>,
    classifiers: Option<Vec<String>>,
    #[serde(default)]
    expired: bool,
}

#[derive(Deserialize)]
struct CopilotStep {
    name: String,
    op: String,
    account: Option<String>,
    #[serde(default)]
    select: Vec<String>,
    #[serde(default)]
    send: Vec<String>,
    #[serde(default)]
    classify: Vec<String>,
    #[serde(default)]
    reuse_picker: bool,
}

fn backend_factory(backend: &FakeKeyringBackend) -> KeyringBackendFactory {
    let backend = backend.clone();
    Box::new(move || Box::new(backend))
}

async fn saved_account(
    store: &KeychainCredentialStore,
    origin: &Url,
    name: Option<&str>,
    accounts: &HashMap<String, Account>,
) {
    let Some(name) = name else {
        store.delete(PROVIDER_ID).await.unwrap();
        return;
    };
    let account = &accounts[name];
    let endpoint = origin.join(&format!("/account-{name}")).unwrap();
    let port = endpoint.port().expect("explicit fixture port");
    let access = format!(
        "tid=catalog-{name};proxy-ep=127.0.0.1:{port}{};",
        endpoint.path()
    );
    store
        .write(
            PROVIDER_ID,
            &Credential::OAuthToken {
                access: access.into(),
                refresh: "synthetic-unused-catalog-grant".into(),
                expires_at: Some(
                    OffsetDateTime::from_unix_timestamp(if account.expired {
                        0
                    } else {
                        4_102_444_800
                    })
                    .unwrap(),
                ),
                base_url: Some(endpoint.to_string()),
                account_id: None,
                client_id: None,
                enterprise_domain: None,
                available_model_ids: account.chat.clone(),
                available_classifier_model_ids: account.classifiers.clone().map(Arc::new),
                scopes: None,
            },
        )
        .await
        .unwrap();
}

async fn chat(models: &Models, id: &str) -> Value {
    let model = models.get_model(PROVIDER_ID, id).expect("catalog model");
    let request = Request {
        model: id.into(),
        context: normalize_context(Context {
            messages: vec![Message::User(UserMessage {
                timestamp_ms: 0,
                content: vec![InputContent::Text {
                    text: PROMPT.into(),
                }],
            })],
            ..Default::default()
        })
        .unwrap(),
        projection: Default::default(),
        transport: Default::default(),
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
    let mut call = models.stream_simple(
        ChatModelRecord::new(PROVIDER_ID, model),
        request,
        Default::default(),
    );
    let mut events = Vec::new();
    while let Some(event) = call.next().await {
        events.push(serde_json::to_value(event.expect("chat event")).unwrap()["type"].clone());
    }
    let message = call.result().await.expect("chat result");
    let text: String = message
        .content
        .iter()
        .filter_map(|part| match part {
            AssistantContent::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    json!({"id": message.model, "events": events, "text": text,
        "tokens": [message.usage.input_tokens, message.usage.output_tokens],
        "cost": message.usage.cost.total_cost()})
}

async fn classify(models: &Models, id: &str) -> Value {
    let record = models.classifier_model(PROVIDER_ID, id).unwrap();
    let context = ClassifierContext {
        state: json!({"fixture":"copilot-catalog"}),
        questions: [(
            "approved".into(),
            ClassifierQuestion::Bool {
                instructions: "Inspect the fixture".into(),
                true_criteria: "Contains a fixture".into(),
                false_criteria: "Missing".into(),
            },
        )]
        .into(),
        images: None,
    };
    let statuses = Arc::new(Mutex::new(Vec::new()));
    let seen = statuses.clone();
    let result = models
        .classify(
            record,
            context,
            ClassifierCall {
                callbacks: RequestCallbacks::new().with_async_on_response(move |status, _| {
                    seen.lock().unwrap().push(status);
                    async { Ok(()) }
                }),
                ..Default::default()
            },
        )
        .await;
    assert_eq!(result.stop_reason, ClassifierStopReason::Stop, "{result:?}");
    let Some(ClassifierAnswer::Bool { probability }) = result.answers.get("approved") else {
        panic!("missing classifier answer");
    };
    json!({"id": id, "api": result.api, "responseId": result.response_id,
        "heads": *statuses.lock().unwrap(), "probability": probability})
}

// The SDK's offline store consumes a complete snapshot. Compose the typed
// classifier portion for this consumer; product session dispatch remains chat.
async fn sdk_classifiers(
    dir: &Path,
    store: Arc<KeychainCredentialStore>,
    shard: Option<&ModelsStoreEntry>,
) -> Models {
    let mut models = Models::default();
    models.set_credential_store(store);
    register_builtin(
        &mut models,
        Arc::new(opi_ai::auth::AmbientAuthContext),
        Arc::new(opi_ai::http::HttpClientBuilder::new().build().unwrap()),
        &BuiltinOverrides::default(),
    )
    .unwrap();
    if let Some(shard) = shard.filter(|entry| visible(entry)) {
        let mut records = models.get_all_models(Some(PROVIDER_ID));
        for record in &shard.models {
            if let CatalogRecord::Classifier(remote) = record {
                records.retain(
                    |model| !matches!(model, CatalogRecord::Classifier(local) if local.id == remote.id),
                );
                records.push(record.clone());
            }
        }
        let catalog = ModelsStore::open(dir.join("sdk-classifiers.json")).unwrap();
        catalog
            .begin()
            .commit(HashMap::from([(
                PROVIDER_ID.into(),
                ModelsStoreEntry {
                    models: records,
                    ..Default::default()
                },
            )]))
            .await
            .unwrap();
        models.set_models_store(catalog);
        models
            .refresh(ModelsRefreshOptions {
                allow_network: false,
                providers: Some([PROVIDER_ID.to_owned()].into_iter().collect()),
                ..Default::default()
            })
            .await
            .unwrap();
    }
    models
}

/// Drive the product refresh, offline metadata, picker, and chat routes, then
/// examine the typed classifier records through their SDK consumer.
#[tokio::test]
#[ignore = "requires an isolated Copilot product catalog replay directory"]
async fn observe_copilot_product_catalog() {
    let dir = PathBuf::from(std::env::var_os("OPI_COPILOT_PRODUCT_REPLAY").unwrap());
    assert!(dir.is_absolute());
    let fixture: CopilotFixture =
        serde_json::from_slice(&std::fs::read(dir.join("input.json")).unwrap()).unwrap();
    let origin = Url::parse(&fixture.origin).unwrap();
    assert_eq!(origin.host_str(), Some("127.0.0.1"));
    let remote = RemoteCatalog::new(origin.clone()).unwrap();
    let backend = FakeKeyringBackend::new();
    let store = Arc::new(KeychainCredentialStore::new(
        Box::new(backend.clone()),
        dir.clone(),
    ));
    let mut config = OpiConfig::default();
    config.defaults.model = STARTUP.into();
    let mut picker = None;
    let mut steps = Vec::new();
    for step in fixture.steps {
        saved_account(&store, &origin, step.account.as_deref(), &fixture.accounts).await;
        let before = hash_cache(&dir);
        let cancel = CancellationToken::new();
        let wait = (step.op == "cancel").then(|| {
            let cancel = cancel.clone();
            let marker = dir.join(format!("{}.ready", step.name));
            tokio::spawn(async move {
                tokio::time::timeout(Duration::from_secs(8), async {
                    while !marker.is_file() {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .expect("catalog body reached the held response");
                cancel.cancel();
            })
        });
        let error = if step.op == "offline" {
            None
        } else {
            refresh_model_catalogs_with(
                &config,
                &dir,
                backend_factory(&backend),
                step.op != "normal",
                &cancel,
                &remote,
            )
            .await
            .err()
        };
        if let Some(wait) = wait {
            wait.await.unwrap();
        }
        let catalogs = read(&dir).unwrap();
        let shard = catalogs.get(PROVIDER_ID);
        let sdk = sdk_classifiers(&dir, store.clone(), shard).await;
        let (list, diagnostics) =
            build_listing_with_radius(&config, dir.clone(), backend_factory(&backend))
                .await
                .unwrap();
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        let listed: BTreeMap<_, _> = list
            .get_available(Some(PROVIDER_ID))
            .await
            .unwrap()
            .into_iter()
            .map(|(_, model)| (model.id.clone(), model_projection(&model)))
            .collect();
        let bundle = build_provider_bundle(&config, dir.clone(), backend_factory(&backend))
            .await
            .unwrap();
        assert!(bundle.diagnostics.is_empty(), "{:?}", bundle.diagnostics);
        let mut routes = bundle.extra_routes;
        routes.push((bundle.provider, bundle.auth_resolver));
        let models =
            build_harness_collection(routes, vec![], vec![], PROVIDER_ID, Some(bundle.store));
        if !step.reuse_picker {
            let bundle = build_provider_bundle(&config, dir.clone(), backend_factory(&backend))
                .await
                .unwrap();
            picker = Some(
                CodingHarness::builder(
                    bundle.provider,
                    STARTUP.into(),
                    config.clone(),
                    dir.clone(),
                    TrustDecision::Untrusted,
                )
                .tool_selection(ToolSelection::Disabled)
                .global_config_dir(dir.clone())
                .auth_resolver(bundle.auth_resolver)
                .credential_store(bundle.store)
                .extra_routes(bundle.extra_routes)
                .build(),
            );
        }
        let picker = picker.as_mut().expect("picker session");
        let mut choices: Vec<_> = picker
            .available_model_picker_items()
            .await
            .unwrap()
            .into_iter()
            .map(|item| item.id.split_once(':').unwrap().1.to_owned())
            .collect();
        choices.sort();
        let mut selections = Vec::new();
        for id in step.select {
            let ok = picker
                .select_available_model(format!("{PROVIDER_ID}:{id}"))
                .await
                .is_ok();
            selections.push(json!([id, ok]));
        }
        let mut chats = Vec::new();
        for id in step.send {
            chats.push(chat(&models, &id).await);
        }
        let mut classified = Vec::new();
        for id in step.classify {
            classified.push(classify(&sdk, &id).await);
        }
        let all: BTreeMap<_, _> = models
            .get_models(Some(PROVIDER_ID))
            .into_iter()
            .map(|model| (model.id.clone(), model_projection(&model)))
            .collect();
        let mut available_classifiers: Vec<_> = sdk
            .get_available_classifiers(Some(PROVIDER_ID))
            .await
            .unwrap()
            .into_iter()
            .map(|model| model.id)
            .collect();
        available_classifiers.sort();
        steps.push(json!({
            "name": step.name, "listed": listed, "all": all, "picker": choices,
            "changed": before != hash_cache(&dir), "stored": shard.map(stored_projection),
            "cancelled": cancel.is_cancelled(), "error": !cancel.is_cancelled() && error.is_some(),
            "selected": selections, "chats": chats, "classifiers": available_classifiers,
            "classified": classified,
        }));
    }
    std::fs::write(
        dir.join("result.json"),
        serde_json::to_vec_pretty(&steps).unwrap(),
    )
    .unwrap();
}
