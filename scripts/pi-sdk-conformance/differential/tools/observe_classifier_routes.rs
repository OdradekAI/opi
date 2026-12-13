//! Public CodingHarness driver for the published-product classification replay.

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use opi_ai::callbacks::RequestCallbacks;
use opi_ai::classifier::{
    ClassifierAnswer, ClassifierCall, ClassifierContext, ClassifierImage, ClassifierQuestion,
    ClassifierStopReason,
};
use opi_ai::provider::ProviderError;
use opi_ai::{ApiKeyCredential, Credential, CredentialStore, ModelsError};
use opi_coding_agent::config::{ConfigSource, ExecutionRunMode, stage_config};
use opi_coding_agent::credential_store::{FakeKeyringBackend, KeychainCredentialStore};
use opi_coding_agent::harness::CodingHarness;
use opi_coding_agent::policy::{RunMode, ToolRuntimeConfig, ToolSelection};
use opi_coding_agent::project_trust::TrustDecision;
use opi_coding_agent::provider_factory::{CatalogStartup, build_product_session};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

fn field<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap()
}

async fn open(
    path: &Path,
    model: &str,
    keyring: &FakeKeyringBackend,
    events: &Arc<AtomicUsize>,
) -> (CodingHarness, Arc<KeychainCredentialStore>) {
    let global = path.join("opi");
    let mut config = stage_config(ConfigSource {
        cli_model: Some(model.into()),
        user_config_path: Some(global.join("config.toml")),
        project_dir: Some(path.join("workspace")),
        config_path: None,
        env_model: None,
    })
    .unwrap()
    .with_pi_profile(Some(&path.join("pi")))
    .finalize_with_project(false)
    .unwrap();
    let keyring = keyring.clone();
    let (bundle, refresh) = build_product_session(
        &mut config,
        global.clone(),
        Box::new(move || Box::new(keyring)),
        CatalogStartup::Offline,
    )
    .await
    .unwrap();
    assert!(refresh.is_none());
    let mut harness = CodingHarness::builder(
        bundle.provider,
        model.into(),
        config,
        path.join("workspace"),
        TrustDecision::Untrusted,
    )
    .global_config_dir(global)
    .execution_mode(ExecutionRunMode::Rpc)
    .tool_config(
        ToolRuntimeConfig::resolve(RunMode::NonInteractive, false, ToolSelection::Disabled)
            .unwrap(),
    )
    .credential_store(bundle.store.clone())
    .auth_resolver(bundle.auth_resolver)
    .extra_routes(bundle.extra_routes)
    .build();
    let events = events.clone();
    harness.subscribe(Box::new(move |_| {
        events.fetch_add(1, Ordering::Relaxed);
    }));
    (harness, bundle.store)
}

async fn classify(harness: &CodingHarness, fixture: &Value, step: &Value) -> Value {
    let event_log = Arc::new(Mutex::new(Vec::<Value>::new()));
    let payload = event_log.clone();
    let response = event_log.clone();
    let cancel = CancellationToken::new();
    let cancel_on_head = cancel.clone();
    let hold = step["mode"] == "hold";
    let callbacks = RequestCallbacks::new()
        .with_on_payload(Arc::new(move |body| {
            payload.lock().unwrap().push(json!(["payload"]));
            let mut payload = body.clone();
            payload["fixture_hook"] = json!("applied");
            Ok(Some(payload))
        }))
        .with_on_response(Arc::new(move |status, _| {
            response.lock().unwrap().push(json!(["response", status]));
            if hold {
                cancel_on_head.cancel();
            }
            Ok(())
        }));
    let owner = field(fixture, "provider");
    let context = ClassifierContext {
        state: json!({"fixture": "product"}),
        questions: [(
            "approved".into(),
            ClassifierQuestion::Bool {
                instructions: "Inspect the fixture".into(),
                true_criteria: "Fixture found".into(),
                false_criteria: "Fixture missing".into(),
            },
        )]
        .into(),
        images: fixture["images"].as_bool().unwrap().then(|| {
            vec![ClassifierImage {
                mime_type: "image/png".into(),
                data: "cG5n".into(),
            }]
        }),
    };
    let result = harness
        .classify(
            owner,
            field(step, "model"),
            context,
            ClassifierCall {
                timeout: Some(Duration::from_secs(5)),
                extra_headers: vec![("x-fixture-step".into(), field(step, "name").into())],
                callbacks,
                cancel,
                ..Default::default()
            },
        )
        .await;
    let result = match result {
        Ok(result) => result,
        Err(ModelsError::NotAClassifierModel { .. }) => return json!({"events": [["selection"]]}),
        Err(error) => panic!("{error}"),
    };
    let stop = match result.stop_reason {
        ClassifierStopReason::Stop => "stop",
        ClassifierStopReason::Error => "error",
        ClassifierStopReason::Aborted => "aborted",
    };
    let mut events = std::mem::take(&mut *event_log.lock().unwrap());
    events.push(json!(["result", stop]));
    let probability = match result.answers.get("approved") {
        Some(ClassifierAnswer::Bool { probability }) => Some(*probability),
        None => None,
        _ => panic!("unexpected classifier answer"),
    };
    let cause = match result.error {
        Some(ProviderError::CredentialNeeded { .. }) => Some("missing"),
        Some(ProviderError::Cancelled) => Some("cancelled"),
        Some(_) => Some("provider"),
        None => None,
    };
    json!({"events": events, "result": {"api": result.api, "provider": result.provider,
        "model": result.model, "probability": probability, "id": result.response_id,
        "error": result.error_message, "cause": cause}})
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let dir = std::env::args_os().nth(1).unwrap();
    let dir = Path::new(&dir);
    let fixture: Value =
        serde_json::from_slice(&std::fs::read(dir.join("fixture.json")).unwrap()).unwrap();
    let origin = field(&fixture, "origin");
    let peer: std::net::SocketAddrV4 = origin.strip_prefix("http://").unwrap().parse().unwrap();
    assert!(peer.ip().is_loopback());
    let model = field(&fixture, "active");
    let owner = field(&fixture, "provider");
    let keyring = FakeKeyringBackend::new();
    let keyring = if fixture["envOnly"] == true {
        keyring.with_unavailable()
    } else {
        keyring
    };
    let agent_events = Arc::new(AtomicUsize::new(0));
    let (mut harness, mut store) = open(dir, model, &keyring, &agent_events).await;
    let mut rows = Vec::new();
    for step in fixture["steps"].as_array().unwrap() {
        let name = field(step, "name");
        if step["mode"] == "reopen" {
            harness.close_session().await.unwrap();
            (harness, store) = open(dir, model, &keyring, &agent_events).await;
        }
        if let Some(key) = step["set"].as_str() {
            store
                .write(
                    owner,
                    &Credential::ApiKey(ApiKeyCredential::new(
                        Some(key.to_owned().into()),
                        Default::default(),
                    )),
                )
                .await
                .unwrap();
        }
        let session_path = harness.session().map(|session| session.session_path());
        let history = session_path.and_then(|path| std::fs::read(path).ok());
        let output = match field(step, "action") {
            "list" => {
                let known = harness
                    .classifier_model(owner, field(step, "model"))
                    .ok()
                    .map(|model| json!([model.api, model.id]));
                let mut available: Vec<_> = harness
                    .available_classifiers(Some(owner))
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|model| model.id)
                    .collect();
                available.sort();
                json!({"known": known, "available": available})
            }
            "call" => classify(&harness, &fixture, step).await,
            other => panic!("unknown action {other}"),
        };
        assert_eq!(
            history,
            session_path.and_then(|path| std::fs::read(path).ok())
        );
        assert_eq!(harness.model_spec(), model);
        rows.push(json!({"name": name, "output": output}));
    }
    assert_eq!(agent_events.load(Ordering::Relaxed), 0);
    harness.close_session().await.unwrap();
    println!("{}", json!(rows));
}
