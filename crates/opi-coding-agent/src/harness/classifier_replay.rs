use super::CodingHarness;
use crate::config::{ExecutionRunMode, OpiConfig};
use crate::policy::{RunMode, ToolRuntimeConfig, ToolSelection};
use crate::project_trust::TrustDecision;
use crate::provider_factory::{CatalogStartup, build_product_session};
use crate::replay_keyring::ReplayKeyring;
use opi_ai::callbacks::RequestCallbacks;
use opi_ai::classifier::{
    ClassifierAnswer, ClassifierCall, ClassifierContext, ClassifierQuestion, ClassifierStopReason,
};
use opi_ai::{Credential, CredentialStore, ModelsError};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const PROVIDER: &str = "github-copilot";

async fn open(root: &Path, model: &str) -> CodingHarness {
    let mut config = OpiConfig::default();
    config.defaults.model = model.into();
    config.startup_model_explicit = true;
    let keychain = root.join("keychain");
    let global_dir = root.join("opi");
    let (bundle, refresh) = build_product_session(
        &mut config,
        global_dir.clone(),
        Box::new(move || Box::new(ReplayKeyring(keychain))),
        CatalogStartup::Offline,
    )
    .await
    .unwrap();
    assert!(refresh.is_none());
    CodingHarness::builder(
        bundle.provider,
        model.into(),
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

async fn set_account(harness: &CodingHarness, account: &Value, origin: &str) {
    let store = harness.credential_store.as_ref().unwrap();
    if account.is_null() {
        store.delete(PROVIDER).await.unwrap();
        return;
    }
    let name = account["name"].as_str().unwrap();
    let host = origin.strip_prefix("http://").unwrap();
    store
        .write(
            PROVIDER,
            &Credential::OAuthToken {
                access: format!("tid=fixture-{name};proxy-ep={host}/account-{name};").into(),
                refresh: "synthetic-unused-grant".into(),
                expires_at: Some(
                    time::OffsetDateTime::from_unix_timestamp(
                        if account["expired"].as_bool().unwrap_or(false) {
                            1
                        } else {
                            4_102_444_800
                        },
                    )
                    .unwrap(),
                ),
                base_url: Some(format!("{origin}/account-{name}")),
                account_id: None,
                client_id: None,
                enterprise_domain: None,
                available_model_ids: serde_json::from_value(account["chat"].clone()).unwrap(),
                available_classifier_model_ids: serde_json::from_value::<Option<Vec<String>>>(
                    account["classifiers"].clone(),
                )
                .unwrap()
                .map(Arc::new),
                scopes: None,
            },
        )
        .await
        .unwrap();
}

async fn wait_for(root: &Path, name: &str, marker: &str) {
    let file = root.join(format!("{name}.{marker}"));
    tokio::time::timeout(Duration::from_secs(8), async {
        while !file.is_file() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("classifier replay checkpoint");
}

async fn classify(harness: &CodingHarness, root: &Path, fixture: &Value, step: &Value) -> Value {
    let name = step["name"].as_str().unwrap();
    let id = step["id"].as_str().unwrap();
    let provider = step["provider"].as_str().unwrap_or(PROVIDER);
    let question = &fixture["context"]["questions"]["approved"];
    assert_eq!(question["type"], "bool");
    let context = ClassifierContext {
        state: fixture["context"]["state"].clone(),
        questions: [(
            "approved".to_owned(),
            ClassifierQuestion::Bool {
                instructions: question["instructions"].as_str().unwrap().into(),
                true_criteria: question["criteria"]["true"].as_str().unwrap().into(),
                false_criteria: question["criteria"]["false"].as_str().unwrap().into(),
            },
        )]
        .into_iter()
        .collect(),
        images: None,
    };
    let mode = step["mode"].as_str().unwrap_or("");
    let events = Arc::new(Mutex::new(Vec::new()));
    let payload_events = events.clone();
    let response_events = events.clone();
    let head_path = root.join(format!("{name}.headers"));
    let callbacks = RequestCallbacks::default()
        .with_on_payload(Arc::new(move |body| {
            payload_events.lock().unwrap().push(json!(["payload"]));
            let mut body = body.clone();
            body["fixture_hook"] = json!("applied");
            Ok(Some(body))
        }))
        .with_on_response(Arc::new(move |status, headers| {
            let attempt = headers
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case("x-fixture-attempt"));
            response_events.lock().unwrap().push(json!([
                "response",
                status,
                attempt.map(|(_, v)| v)
            ]));
            std::fs::write(head_path.with_extension(format!("headers-{status}")), []).unwrap();
            Ok(())
        }));
    let call = ClassifierCall {
        callbacks,
        extra_headers: vec![
            ("X-Fixture-Option".into(), "product-sdk".into()),
            ("X-Fixture-Step".into(), name.into()),
        ],
        timeout: Some(Duration::from_secs(10)),
        ..Default::default()
    };
    let cancel = call.cancel.clone();
    if mode == "pre-cancel" {
        cancel.cancel();
    }
    let classification = harness.classify(provider, id, context, call);
    let result = if mode.starts_with("cancel-") {
        let (result, ()) = tokio::join!(classification, cancel_after(root, name, mode, cancel));
        result
    } else {
        classification.await
    };
    let mut events = std::mem::take(&mut *events.lock().unwrap());
    let result = match result {
        Ok(result) => result,
        Err(ModelsError::NotAClassifierModel { provider, id }) => {
            events.push(json!(["selection-error"]));
            return json!({"events": events, "selection": [provider, id]});
        }
        Err(error) => panic!("{error}"),
    };
    let terminal = match result.stop_reason {
        ClassifierStopReason::Stop => "stop",
        ClassifierStopReason::Error => "error",
        ClassifierStopReason::Aborted => "aborted",
    };
    events.push(json!(["result", terminal]));
    let probability = match result.answers.get("approved") {
        Some(ClassifierAnswer::Bool { probability }) => Some(*probability),
        None => None,
        _ => panic!("unexpected answer type"),
    };
    json!({"events": events, "result": {
        "api": result.api, "provider": result.provider, "model": result.model,
        "responseId": result.response_id, "probability": probability,
        "usage": result.usage.map(|u| (u.input_tokens, u.output_tokens, u.cache_read_tokens, u.cache_write_tokens, u.total_tokens)),
        "cost": result.cost.map(|cost| cost.total), "error": result.error_message,
    }})
}

async fn cancel_after(root: &Path, name: &str, mode: &str, cancel: CancellationToken) {
    if mode == "cancel-headers" || mode == "cancel-body" {
        wait_for(root, name, "ready").await;
    }
    if mode != "cancel-headers" {
        let marker = if mode == "cancel-backoff" {
            "headers-503"
        } else {
            "headers-200"
        };
        wait_for(root, name, marker).await;
        // Allow the client to enter the held body read or retry delay.
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    cancel.cancel();
}

/// Subprocess driver for the paired Pi product registry and Rust harness.
#[tokio::test]
#[ignore = "requires the isolated classifier replay peer"]
async fn observe_product_classifiers() {
    let root = PathBuf::from(std::env::var_os("OPI_CLASSIFIER_REPLAY_DIR").unwrap());
    assert!(root.is_absolute());
    let fixture: Value =
        serde_json::from_slice(&std::fs::read(root.join("input.json")).unwrap()).unwrap();
    let origin = fixture["origin"].as_str().unwrap();
    let peer: std::net::SocketAddrV4 = origin.strip_prefix("http://").unwrap().parse().unwrap();
    assert_eq!(*peer.ip(), std::net::Ipv4Addr::LOCALHOST);
    let model = fixture["activeModel"].as_str().unwrap();
    let mut harness = open(&root, model).await;
    let agent_events = Arc::new(Mutex::new(0));
    let mut out = Vec::new();
    for step in fixture["steps"].as_array().unwrap() {
        let name = step["name"].as_str().unwrap();
        let action = step["action"].as_str().unwrap();
        if action == "reopen" {
            harness.close_session().await.unwrap();
            harness = open(&root, model).await;
        }
        let before = harness.agent.messages_snapshot();
        let event_delta = agent_events.clone();
        if out.is_empty() || action == "reopen" {
            harness.subscribe(Box::new(move |_| *event_delta.lock().unwrap() += 1));
        }
        if let Some(account) = step.get("account") {
            set_account(&harness, account, origin).await;
        }
        let output = if action == "classify" {
            classify(&harness, &root, &fixture, step).await
        } else {
            let mut available: Vec<_> = harness
                .available_classifiers(Some(PROVIDER))
                .await
                .unwrap()
                .into_iter()
                .map(|model| model.id)
                .collect();
            available.sort_unstable();
            let records: Vec<_> = fixture["lookup"]
                .as_array()
                .unwrap()
                .iter()
                .map(|id| {
                    harness
                        .classifier_model(PROVIDER, id.as_str().unwrap())
                        .ok()
                        .map(|model| {
                            json!([
                                model.id,
                                model.api.as_str(),
                                model.name,
                                model.context_window,
                                model.base_url
                            ])
                        })
                })
                .collect();
            json!({"available": available, "records": records})
        };
        assert_eq!(harness.model_spec(), model);
        assert_eq!(
            serde_json::to_value(harness.agent.messages_snapshot()).unwrap(),
            serde_json::to_value(before).unwrap()
        );
        out.push(json!({"name": name, "output": output}));
    }
    assert_eq!(*agent_events.lock().unwrap(), 0);
    harness.close_session().await.unwrap();
    std::fs::write(
        root.join("result.json"),
        serde_json::to_vec_pretty(&out).unwrap(),
    )
    .unwrap();
}
