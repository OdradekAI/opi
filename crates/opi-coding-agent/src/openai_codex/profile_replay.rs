//! Public Models replay with the product's migrated credential store and proxy.

use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::time::Duration;

use futures_util::StreamExt;
use opi_ai::auth::oauth::codex::require_codex_account_id;
use opi_ai::auth::{AmbientAuthContext, InMemoryCredentialStore, OAuthCredential};
use opi_ai::callbacks::RequestCallbacks;
use opi_ai::http::{HttpClientBuilder, RedirectPolicy, TlsOptions};
use opi_ai::message::{AssistantContent, InputContent, Message, UserMessage};
use opi_ai::provider::{CacheRetention, ThinkingConfig, TransportPreference};
use opi_ai::providers::collection::{BuiltinOverrides, register_builtin};
use opi_ai::transcript::{Context, normalize_context};
use opi_ai::{ChatModelRecord, Credential, CredentialStore, SimpleOptions};
use serde::Deserialize;
use serde_json::{Value, json};
use time::OffsetDateTime;

use super::*;
use crate::config::{ConfigSource, stage_config};
use crate::replay_keyring::ReplayKeyring;

const MODEL: &str = "gpt-5.6-luna";
const PROMPT: &str = "Reply with only the word OK.";
const LONG_PROMPT: &str = "Write 30 numbered lines, each containing a color followed by a fruit.";

#[derive(Deserialize)]
struct LiveAccess {
    access: String,
    expires: i64,
}

#[derive(Deserialize)]
struct Command {
    step: String,
    #[serde(default)]
    cancel: bool,
    #[serde(default)]
    inputs: Vec<String>,
    #[serde(default)]
    sse: bool,
}

fn report(value: Value) {
    println!("CODEX_PROFILE {value}");
    std::io::stdout().flush().unwrap();
}

#[tokio::test]
#[ignore = "driven by the isolated Codex profile and CONNECT replay"]
async fn observe_saved_codex() {
    let (send, mut input) = tokio::sync::mpsc::channel(1);
    let reader = tokio::task::spawn_blocking(move || {
        for line in std::io::stdin().lock().lines() {
            if send.blocking_send(line.unwrap()).is_err() {
                break;
            }
        }
    });
    let mode = std::env::var("OPI_CODEX_PROFILE_MODE").expect("explicit replay mode");
    let root = PathBuf::from(std::env::var_os("OPI_CODEX_PROFILE_ROOT").unwrap());
    assert!(root.is_absolute());
    let (store, model, config): (Arc<dyn CredentialStore>, _, _) = match mode.as_str() {
        "fixture" => {
            let user = root.join("opi");
            let keychain = root.join("synthetic-keychain");
            let mut config = stage_config(ConfigSource {
                cli_model: None,
                config_path: None,
                env_model: None,
                project_dir: None,
                user_config_path: Some(user.join("config.toml")),
            })
            .unwrap()
            .with_pi_profile(Some(&root.join("pi")))
            .finalize_with_project(false)
            .unwrap();
            let (bundle, _) = build_product_session(
                &mut config,
                user,
                Box::new(move || Box::new(ReplayKeyring(keychain))),
                CatalogStartup::Offline,
            )
            .await
            .unwrap();
            assert_eq!(bundle.provider.id(), CODEX);
            assert_eq!(config.defaults.model, format!("{CODEX}:{MODEL}"));
            (bundle.store, MODEL, config)
        }
        "live-access-only" => {
            let line = zeroize::Zeroizing::new(input.recv().await.expect("access over stdin"));
            let saved: LiveAccess = serde_json::from_str(&line).expect("live access record shape");
            let expires = OffsetDateTime::from_unix_timestamp(saved.expires).unwrap();
            assert!(expires > OffsetDateTime::now_utc() + time::Duration::minutes(6));
            let credential = require_codex_account_id(OAuthCredential {
                access: saved.access.into(),
                refresh: "refresh-disabled-for-live-probe".into(),
                expires_at: Some(expires),
                base_url: None,
                account_id: None,
                client_id: None,
                enterprise_domain: None,
                available_model_ids: None,
                available_classifier_model_ids: None,
                scopes: None,
            })
            .expect("Codex account claim");
            let store = Arc::new(InMemoryCredentialStore::new());
            store.write(CODEX, &credential.into()).await.unwrap();
            (store, MODEL, OpiConfig::default())
        }
        _ => panic!("unsupported replay mode"),
    };
    let mut tls = TlsOptions::new();
    if mode == "fixture" {
        let ca = std::fs::read(std::env::var_os("OPI_CODEX_PROFILE_CA").unwrap()).unwrap();
        tls = tls.with_explicit_roots_pem(&ca).unwrap();
    }
    let proxy = codex_proxy(&config).unwrap();
    let proxy_url =
        reqwest::Url::parse(proxy.url.as_deref().expect("explicit loopback proxy")).unwrap();
    assert_eq!(proxy_url.scheme(), "http");
    assert_eq!(proxy_url.host_str(), Some("127.0.0.1"));
    assert!(proxy.no_proxy.is_none());
    let transport = Arc::new(
        HttpClientBuilder::new()
            .proxy(proxy)
            .tls(tls)
            .redirects(RedirectPolicy::None)
            .build()
            .unwrap(),
    );
    let mut models = Models::new();
    models.set_credential_store(store.clone());
    register_builtin(
        &mut models,
        Arc::new(AmbientAuthContext),
        transport,
        &BuiltinOverrides::default(),
    )
    .unwrap();
    let info = models.get_model(CODEX, model).unwrap();
    assert_eq!(
        info.base_url.as_deref(),
        Some("https://chatgpt.com/backend-api")
    );
    report(
        json!({"selected": model, "stored": matches!(store.read(CODEX).await.unwrap(), Some(Credential::OAuthToken { .. }))}),
    );
    while let Some(line) = input.recv().await {
        let command: Command = serde_json::from_str(&line).expect("replay command");
        if command.step == "cleanup" {
            let (cleanup, incomplete) = match models.cleanup_session_resources(None).await {
                Ok(cleanup) => (cleanup, false),
                Err(opi_ai::codex_resources::CleanupError::Incomplete { report }) => (report, true),
                Err(_) => panic!("invalid global cleanup request"),
            };
            report(
                json!({"closed": cleanup.closed_connections, "cleared": cleanup.cleared_fallback_sessions,
                "incomplete": incomplete, "unconfirmed": cleanup.unconfirmed_effects.len()}),
            );
        } else {
            let outcome = tokio::time::timeout(
                Duration::from_secs(40),
                observe(&models, info.clone(), command),
            )
            .await
            .expect("bounded Codex reply");
            report(outcome);
        }
    }
    reader.await.unwrap();
}

async fn observe(models: &Models, info: ModelInfo, command: Command) -> Value {
    let callbacks = Arc::new(std::sync::Mutex::new(Vec::new()));
    let payload = callbacks.clone();
    let response = callbacks.clone();
    let raw = callbacks.clone();
    let projected = Arc::new(std::sync::Mutex::new(Value::Null));
    let body_log = projected.clone();
    let terminal_status = Arc::new(std::sync::Mutex::new(None));
    let terminal_log = terminal_status.clone();
    let cancel = tokio_util::sync::CancellationToken::new();
    let messages = if command.inputs.is_empty() {
        vec![if command.cancel { LONG_PROMPT } else { PROMPT }.to_owned()]
    } else {
        assert!(command.inputs.iter().all(|text| text == PROMPT));
        command.inputs
    };
    let request = Request {
        projection: Default::default(),
        transport: if command.sse { TransportPreference::Sse } else { TransportPreference::Auto },
        model: format!("{CODEX}:{MODEL}"),
        context: normalize_context(Context {
            system_prompt: None,
            messages: messages.into_iter().map(|text| Message::User(UserMessage {
                content: vec![InputContent::Text { text }], timestamp_ms: 0,
            })).collect(),
            tools: Vec::new(),
        }).unwrap(),
        max_tokens: None,
        temperature: None,
        sampling_params: Default::default(),
        thinking: ThinkingConfig { enabled: true, budget_tokens: None, level: opi_ai::ThinkingLevel::Low },
        stop_sequences: vec![],
        metadata: None,
        cancel: cancel.clone(),
        timeout: Some(Duration::from_secs(32)),
        extra_headers: vec![],
        cache_retention: CacheRetention::Short,
        session_id: Some(command.step),
        telemetry_context: None,
        callbacks: RequestCallbacks::new()
            .with_on_payload(Arc::new(move |body| {
                payload.lock().unwrap().push("payload".to_owned());
                *body_log.lock().unwrap() = json!({"model": body["model"], "store": body["store"],
                    "stream": body["stream"], "input": body["input"], "max_output_tokens": body["max_output_tokens"]});
                Ok(None)
            }))
            .with_on_response(Arc::new(move |status, _| {
                response.lock().unwrap().push(format!("response:{status}"));
                Ok(())
            }))
            .with_on_raw(Arc::new(move |event| {
                if let Some(kind) = event["type"].as_str().filter(|kind| valid_raw_kind(kind)) {
                    raw.lock().unwrap().push(format!("raw:{kind}"));
                    if matches!(kind, "response.completed" | "response.done" | "response.failed") {
                        *terminal_log.lock().unwrap() = event["response"]["status"]
                            .as_str()
                            .filter(|status| matches!(*status, "completed" | "cancelled" | "failed" | "incomplete"))
                            .map(str::to_owned);
                    }
                }
                Ok(())
            })),
    };
    let mut call = models.stream_simple(
        ChatModelRecord::new(CODEX, info),
        request,
        SimpleOptions::default(),
    );
    let mut events = Vec::new();
    while let Some(event) = call.next().await {
        let kind = match event {
            Ok(event) => serde_json::to_value(event).unwrap()["type"]
                .as_str()
                .unwrap()
                .to_owned(),
            Err(_) => "error".to_owned(),
        };
        if command.cancel && kind == "text_delta" {
            cancel.cancel();
        }
        events.push(kind);
    }
    let outcome = call.result_after_cleanup().await;
    let message = outcome.as_ref().unwrap_or_else(|failure| failure.message());
    let text: String = message
        .content
        .iter()
        .filter_map(|part| match part {
            AssistantContent::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    let cause = outcome.as_ref().err().map(|failure| match failure.cause() {
        ProviderError::Cancelled => "cancelled",
        ProviderError::AuthFailed(_) => "auth_failed",
        ProviderError::CredentialNeeded { .. } => "credential_needed",
        ProviderError::Timeout => "timeout",
        _ => "other",
    });
    json!({"events": events, "callbacks": *callbacks.lock().unwrap(), "payload": *projected.lock().unwrap(),
        "stop": message.stop_reason, "ok": text.trim() == "OK", "textPresent": !text.is_empty(), "cause": cause,
        "terminalStatus": *terminal_status.lock().unwrap(), "callerCancelled": cancel.is_cancelled()})
}

fn valid_raw_kind(kind: &str) -> bool {
    matches!(
        kind,
        "response.created"
            | "response.in_progress"
            | "response.output_item.added"
            | "response.content_part.added"
            | "response.output_text.delta"
            | "response.output_text.done"
            | "response.content_part.done"
            | "response.output_item.done"
            | "response.completed"
            | "response.done"
            | "response.failed"
            | "error"
    )
}
