use super::CodingHarness;
use crate::config::{ExecutionRunMode, OpiConfig};
use crate::policy::{RunMode, ToolRuntimeConfig, ToolSelection};
use crate::project_trust::TrustDecision;
use crate::provider_factory::{CatalogStartup, build_product_session, refresh_model_catalogs_with};
use crate::replay_keyring::ReplayKeyring;
use opi_ai::auth::AmbientAuthContext;
use opi_ai::callbacks::RequestCallbacks;
use opi_ai::catalog::{CatalogInputModality, CatalogOperation, CatalogRecord};
use opi_ai::http::HttpClient;
use opi_ai::images::{
    ImageModelRecord, ImageOutputModality, ImagesCall, ImagesContext, ImagesInput, ImagesOutput,
    ImagesResult, ImagesStopReason,
};
use opi_ai::providers::collection::{BuiltinOverrides, register_builtin};
use opi_ai::{Credential, CredentialStore, InMemoryCredentialStore, Models, ModelsError};
use serde_json::{Value, json};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const PROVIDER: &str = "openrouter";
const ACTIVE_MODEL: &str = "openai:gpt-4.1";

fn backend(root: &Path) -> crate::credential_store::KeyringBackendFactory {
    let keychain = root.join("keychain");
    Box::new(move || Box::new(ReplayKeyring(keychain)))
}

async fn open(root: &Path, mut config: OpiConfig) -> CodingHarness {
    let global_dir = root.join("opi");
    let (bundle, refresh) = build_product_session(
        &mut config,
        global_dir.clone(),
        backend(root),
        CatalogStartup::Offline,
    )
    .await
    .unwrap();
    assert!(refresh.is_none());
    CodingHarness::builder(
        bundle.provider,
        ACTIVE_MODEL.into(),
        config,
        root.join("workspace"),
        TrustDecision::Untrusted,
    )
    .global_config_dir(global_dir)
    .execution_mode(ExecutionRunMode::Rpc)
    .tool_config(
        ToolRuntimeConfig::resolve(RunMode::NonInteractive, false, ToolSelection::Disabled)
            .unwrap(),
    )
    .session_dir_for_test(root.join("sessions"))
    .credential_store(bundle.store)
    .auth_resolver(bundle.auth_resolver)
    .extra_routes(bundle.extra_routes)
    .build()
}

async fn set_account(store: &dyn CredentialStore, account: &Value) {
    let Some(account) = account.as_str() else {
        store.delete(PROVIDER).await.unwrap();
        return;
    };
    let key = format!("synthetic-openrouter-{account}");
    let credential = if account == "oauth" {
        // OpenRouter's access field is a permanent API key.
        Credential::OAuthToken {
            access: key.into(),
            refresh: "synthetic-unused-refresh".into(),
            expires_at: Some(time::OffsetDateTime::UNIX_EPOCH),
            base_url: None,
            account_id: None,
            client_id: None,
            enterprise_domain: None,
            available_model_ids: None,
            available_classifier_model_ids: None,
            scopes: None,
        }
    } else {
        Credential::ApiKey(key.into())
    };
    store.write(PROVIDER, &credential).await.unwrap();
}

fn record(model: ImageModelRecord) -> Value {
    let input = model
        .input
        .into_iter()
        .map(|item| match item {
            CatalogInputModality::Text => "text",
            CatalogInputModality::Image => "image",
        })
        .collect::<Vec<_>>();
    let output = model
        .output
        .into_iter()
        .map(|item| match item {
            ImageOutputModality::Text => "text",
            ImageOutputModality::Image => "image",
        })
        .collect::<Vec<_>>();
    json!({
        "id": model.id, "api": model.api, "name": model.name, "provider": model.provider_id,
        "baseUrl": model.base_url, "headers": model.headers,
        "input": input, "output": output, "inputLimits": model.input_limits,
        "rates": model.cost.map(|r| [r.input, r.output, r.cache_read, r.cache_write]),
    })
}

fn known_model(model: Result<ImageModelRecord, ModelsError>) -> Value {
    match model {
        Ok(model) => record(model),
        Err(ModelsError::NotAnImageModel { .. }) => Value::Null,
        Err(error) => panic!("{error}"),
    }
}

async fn catalog(harness: &CodingHarness, lookup: &[Value]) -> Value {
    let mut available: Vec<_> = harness
        .available_images(Some(PROVIDER))
        .await
        .unwrap()
        .into_iter()
        .map(|model| model.id)
        .collect();
    available.sort_unstable();
    let mut global: Vec<_> = harness
        .available_images(None)
        .await
        .unwrap()
        .into_iter()
        .map(|model| model.id)
        .collect();
    global.sort_unstable();
    assert_eq!(available, global);
    assert!(
        harness
            .available_images(Some("openai"))
            .await
            .unwrap()
            .is_empty()
    );
    let mut known = Vec::new();
    for id in lookup.iter().map(|value| value.as_str().unwrap()) {
        known.push(known_model(harness.image_model(PROVIDER, id).await));
    }
    json!({"available": available, "known": known})
}

async fn wait_ready(root: &Path, name: &str) {
    let ready = root.join(format!("{name}.ready"));
    tokio::time::timeout(Duration::from_secs(7), async {
        while !ready.is_file() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("image replay peer checkpoint");
}

async fn generate<Fut>(
    root: &Path,
    step: &Value,
    default_input: &[Value],
    extra_headers: Vec<(String, String)>,
    run: impl FnOnce(ImagesContext, ImagesCall) -> Fut,
) -> Value
where
    Fut: Future<Output = Result<ImagesResult, ModelsError>>,
{
    let name = step["name"].as_str().unwrap();
    let mode = step["mode"].as_str().unwrap_or_default();
    let input = step["input"]
        .as_array()
        .map_or(default_input, Vec::as_slice);
    let context = ImagesContext {
        input: input
            .iter()
            .map(|part| match part["type"].as_str().unwrap() {
                "text" => ImagesInput::Text {
                    text: part["text"].as_str().unwrap().into(),
                },
                "image" => ImagesInput::Image {
                    data: part["data"].as_str().unwrap().into(),
                    mime_type: part["mimeType"].as_str().unwrap().into(),
                },
                other => panic!("unknown fixture input {other}"),
            })
            .collect(),
    };
    let events = Arc::new(Mutex::new(Vec::new()));
    let payload_events = events.clone();
    let response_events = events.clone();
    let body_release = root.join(format!("{name}.body-release"));
    let gated = mode == "gated-body";
    let callbacks = RequestCallbacks::default()
        .with_on_payload(Arc::new(move |body| {
            payload_events.lock().unwrap().push(json!(["payload"]));
            let mut body = body.clone();
            body["fixture_hook"] = json!("applied");
            Ok(Some(body))
        }))
        .with_on_response(Arc::new(move |status, headers| {
            assert!(
                !gated || body_release.is_file(),
                "response observer ran before body release"
            );
            let attempt = headers
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case("x-fixture-attempt"));
            response_events.lock().unwrap().push(json!([
                "response",
                status,
                attempt.map(|(_, value)| value)
            ]));
            Ok(())
        }));
    let call = ImagesCall {
        callbacks,
        extra_headers: extra_headers
            .into_iter()
            .chain([
                ("X-Fixture-Step".into(), name.into()),
                ("X-Fixture-Option".into(), "product-sdk".into()),
            ])
            .collect(),
        timeout: Some(Duration::from_secs(10)),
        ..Default::default()
    };
    let cancel = call.cancel.clone();
    if mode == "pre-cancel" {
        cancel.cancel();
    }
    let operation = run(context, call);
    let (result, ()) = tokio::join!(operation, async {
        if mode.starts_with("cancel-") || gated {
            wait_ready(root, name).await;
            if mode != "cancel-heads" {
                tokio::time::sleep(Duration::from_millis(70)).await;
            }
            if gated {
                assert_eq!(*events.lock().unwrap(), vec![json!(["payload"])]);
                std::fs::write(root.join(format!("{name}.release")), []).unwrap();
            } else {
                cancel.cancel();
            }
        }
    });
    let mut events = std::mem::take(&mut *events.lock().unwrap());
    let result = match result {
        Ok(result) => result,
        Err(ModelsError::NotAnImageModel { provider, id }) => {
            events.push(json!(["selection-error"]));
            return json!({ "events": events, "selection": [provider, id] });
        }
        Err(error) => panic!("{error}"),
    };
    let terminal = match result.stop_reason {
        ImagesStopReason::Stop => "stop",
        ImagesStopReason::Error => "error",
        ImagesStopReason::Aborted => "aborted",
    };
    events.push(json!(["result", terminal]));
    let output = result
        .output
        .into_iter()
        .map(|part| match part {
            ImagesOutput::Text { text } => json!({"type": "text", "text": text}),
            ImagesOutput::Image { data, mime_type } => {
                json!({"type": "image", "data": data, "mimeType": mime_type})
            }
        })
        .collect::<Vec<_>>();
    json!({"events": events, "result": {
        "model": result.model, "provider": result.provider, "api": result.api, "output": output,
        "responseId": result.response_id,
        "usage": result.usage.map(|u| (u.input_tokens, u.output_tokens, u.cache_read_tokens, u.cache_write_tokens, u.total_tokens)),
        "cost": result.cost.map(|r| [r.input, r.output, r.cache_read, r.cache_write, r.total]),
        "error": result.error_message,
    }})
}

fn open_sdk(origin: &str, credentials: Arc<InMemoryCredentialStore>) -> Models {
    let mut models = Models::new();
    models.set_credential_store(credentials);
    let overrides = BuiltinOverrides {
        base_urls: [(PROVIDER.into(), format!("{origin}/region/v1"))].into(),
        ..Default::default()
    };
    register_builtin(
        &mut models,
        Arc::new(AmbientAuthContext),
        Arc::new(HttpClient::new()),
        &overrides,
    )
    .unwrap();
    models
}

async fn sdk_catalog(models: &Models, lookup: &[Value]) -> Value {
    let available = |provider| async move {
        let mut rows = models
            .get_available_of_type(CatalogOperation::Image, provider)
            .await
            .unwrap()
            .into_iter()
            .map(|record| match record {
                CatalogRecord::Image(model) => model.id,
                _ => unreachable!("image-only query"),
            })
            .collect::<Vec<_>>();
        rows.sort_unstable();
        rows
    };
    let ids = available(Some(PROVIDER)).await;
    assert_eq!(ids, available(None).await);
    assert!(available(Some("openai")).await.is_empty());
    let known = lookup
        .iter()
        .map(|id| known_model(models.image_model(PROVIDER, id.as_str().unwrap())))
        .collect::<Vec<_>>();
    json!({"available": ids, "known": known})
}

async fn observe_sdk(root: &Path, fixture: &Value, origin: &str) -> Vec<Value> {
    let credentials = Arc::new(InMemoryCredentialStore::new());
    let mut models = open_sdk(origin, credentials.clone());
    let mut results = Vec::new();
    for step in fixture["steps"].as_array().unwrap() {
        if let Some(account) = step.get("account") {
            set_account(credentials.as_ref(), account).await;
        }
        let output = match step["action"].as_str().unwrap() {
            "reopen" => {
                models = open_sdk(origin, credentials.clone());
                sdk_catalog(&models, fixture["lookup"].as_array().unwrap()).await
            }
            "list" => sdk_catalog(&models, fixture["lookup"].as_array().unwrap()).await,
            "generate" => {
                let provider = step["provider"].as_str().unwrap_or(PROVIDER);
                let id = step["id"].as_str().unwrap();
                let headers = vec![
                    ("HTTP-Referer".into(), "https://fixture.invalid/opi".into()),
                    ("X-Title".into(), "opi".into()),
                ];
                generate(
                    root,
                    step,
                    fixture["input"].as_array().unwrap(),
                    headers,
                    |context, call| async {
                        let record = models.image_model(provider, id)?;
                        Ok(models.generate_images(record, context, call).await)
                    },
                )
                .await
            }
            action => panic!("unexpected SDK image replay action {action}"),
        };
        results.push(json!({"name": step["name"], "output": output}));
    }
    results
}

#[tokio::test]
#[ignore = "requires the isolated product image replay peer"]
async fn observe_product_images() {
    let root = PathBuf::from(std::env::var_os("OPI_PRODUCT_IMAGES_REPLAY").unwrap());
    assert!(root.is_absolute());
    let fixture: Value =
        serde_json::from_slice(&std::fs::read(root.join("input.json")).unwrap()).unwrap();
    let origin = fixture["origin"].as_str().unwrap();
    let peer: std::net::SocketAddrV4 = origin.strip_prefix("http://").unwrap().parse().unwrap();
    assert_eq!(*peer.ip(), std::net::Ipv4Addr::LOCALHOST);
    let results = if fixture["entry"] == "sdk" {
        observe_sdk(&root, &fixture, origin).await
    } else {
        observe_product(&root, &fixture, origin).await
    };
    std::fs::write(
        root.join("result.json"),
        serde_json::to_vec_pretty(&results).unwrap(),
    )
    .unwrap();
}

async fn observe_product(root: &Path, fixture: &Value, origin: &str) -> Vec<Value> {
    let mut config = OpiConfig::default();
    config.defaults.model = ACTIVE_MODEL.into();
    config.startup_model_explicit = true;
    config.providers.openrouter.base_url = Some(format!("{origin}/region/v1///"));
    config.providers.openrouter.referer = Some("https://fixture.invalid/opi".into());
    let remote = crate::remote_catalog::RemoteCatalog::new(origin.parse().unwrap()).unwrap();
    let mut harness = open(root, config.clone()).await;
    let event_count = Arc::new(Mutex::new(0));
    let mut results = Vec::new();
    for step in fixture["steps"].as_array().unwrap() {
        let name = step["name"].as_str().unwrap();
        let action = step["action"].as_str().unwrap();
        if let Some(account) = step.get("account") {
            set_account(harness.credential_store.as_ref().unwrap().as_ref(), account).await;
        }
        if action == "reopen" {
            harness.close_session().await.unwrap();
            harness = open(root, config.clone()).await;
        }
        if results.is_empty() || action == "reopen" {
            let count = event_count.clone();
            harness.subscribe(Box::new(move |_| *count.lock().unwrap() += 1));
        }
        let before = harness.agent.messages_snapshot();
        let output = if action == "generate" {
            let provider = step["provider"].as_str().unwrap_or(PROVIDER);
            let id = step["id"].as_str().unwrap();
            generate(
                root,
                step,
                fixture["input"].as_array().unwrap(),
                Vec::new(),
                |context, call| harness.generate_images(provider, id, context, call),
            )
            .await
        } else {
            if action == "refresh" {
                refresh_model_catalogs_with(
                    &config,
                    &root.join("opi"),
                    backend(root),
                    true,
                    &CancellationToken::new(),
                    &remote,
                )
                .await
                .unwrap();
            }
            catalog(&harness, fixture["lookup"].as_array().unwrap()).await
        };
        assert_eq!(harness.model_spec(), ACTIVE_MODEL);
        assert_eq!(
            serde_json::to_value(harness.agent.messages_snapshot()).unwrap(),
            serde_json::to_value(before).unwrap()
        );
        results.push(json!({ "name": name, "output": output }));
    }
    assert_eq!(*event_count.lock().unwrap(), 0);
    harness.close_session().await.unwrap();
    results
}
