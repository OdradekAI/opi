//! External Pi 1.6.1 loopback replay through the public Models boundary.

use std::io::{BufRead, Write};
use std::sync::Mutex;
use std::time::Duration;

use opi_ai::provider::TransportPreference;
use opi_ai::transcript::{Context, normalize_context};
use opi_ai::{ChatModelRecord, Models, SimpleOptions};
use serde::Deserialize;
use serde_json::{Value, json};

use super::*;
use opi_ai::http::{HttpClientBuilder, RedirectPolicy, TlsOptions, proxy_from_env};

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Command {
    Call {
        session: String,
        transport: ReplayTransport,
        input: Vec<String>,
        cancel_after_delta: bool,
    },
    Cleanup {
        session: Option<String>,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
enum ReplayTransport {
    Auto,
    Websocket,
    WebsocketCached,
    Sse,
}

async fn observe_call(
    models: &Models,
    session: String,
    transport: ReplayTransport,
    input: Vec<String>,
    cancel_after_delta: bool,
) -> Value {
    let mut request = request();
    request.transport = match transport {
        ReplayTransport::Auto => TransportPreference::Auto,
        ReplayTransport::Websocket => TransportPreference::Websocket,
        ReplayTransport::WebsocketCached => TransportPreference::WebsocketCached,
        ReplayTransport::Sse => TransportPreference::Sse,
    };
    request.session_id = Some(session);
    request.max_tokens = None;
    request.context = normalize_context(Context {
        system_prompt: Some("system prompt".into()),
        messages: input
            .into_iter()
            .map(|text| {
                Message::User(UserMessage {
                    content: vec![InputContent::Text { text }],
                    timestamp_ms: 0,
                })
            })
            .collect(),
        tools: opi_ai::transcript::get_current_tools(request.context.messages()),
    })
    .expect("context");
    let callbacks = Arc::new(Mutex::new(Vec::new()));
    let payloads = Arc::new(Mutex::new(Vec::new()));
    let payload = payloads.clone();
    let observed = callbacks.clone();
    let raw = callbacks.clone();
    let response = callbacks.clone();
    request.callbacks = RequestCallbacks::new()
        .with_on_payload(Arc::new(move |body| {
            payload.lock().unwrap().push(body.clone());
            observed.lock().unwrap().push("payload".to_owned());
            Ok(None)
        }))
        .with_on_response(Arc::new(move |status, _| {
            response.lock().unwrap().push(format!("response:{status}"));
            Ok(())
        }))
        .with_on_raw(Arc::new(move |event| {
            let kind = event["type"].as_str().unwrap_or("");
            raw.lock().unwrap().push(format!("raw:{kind}"));
            Ok(())
        }));
    let cancel = request.cancel.clone();
    let mut call = models.stream_simple(
        ChatModelRecord::new("openai-codex", model(None)),
        request,
        SimpleOptions::default(),
    );
    let mut events = Vec::new();
    while let Some(event) = call.next().await {
        match event {
            Ok(event) => {
                let event = serde_json::to_value(event).unwrap();
                let kind = event["type"].as_str().unwrap();
                events.push(kind.to_owned());
                if cancel_after_delta && kind == "text_delta" {
                    cancel.cancel();
                }
            }
            Err(_) => events.push("error".into()),
        }
    }
    let result = call.result_after_cleanup().await;
    let message = result.as_ref().unwrap_or_else(|error| error.message());
    let text: String = message
        .content
        .iter()
        .filter_map(|part| match part {
            AssistantContent::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    json!({
        "events": events, "callbacks": *callbacks.lock().unwrap(), "payloads": *payloads.lock().unwrap(),
        "stop": message.stop_reason, "text": text, "responseId": message.response_id,
        "usage": [Some(u64::from(message.usage.input_tokens)), Some(u64::from(message.usage.output_tokens)),
            Some(u64::from(message.usage.cache_read_tokens)), message.usage.total_tokens],
        "error": result.as_ref().err().map(|err| err.cause().to_string()),
        "cancelled": matches!(result.as_ref().err().map(|err| err.cause()), Some(ProviderError::Cancelled)),
        "diagnostics": message.diagnostics,
    })
}

#[tokio::test]
#[ignore = "driven by replay_codex_transport.py against a shared loopback peer"]
async fn observe_codex_transport() {
    let port = std::env::var("OPI_CODEX_REPLAY_PORT")
        .expect("fixture port")
        .parse::<u16>()
        .expect("loopback port number");
    let bearer = std::env::var("OPI_CODEX_REPLAY_BEARER").expect("synthetic bearer");
    let models = if let Some(cert) = std::env::var_os("OPI_CODEX_REPLAY_CA") {
        let ca = std::fs::read(cert).expect("read fixture CA");
        let client = HttpClientBuilder::new()
            .tls(TlsOptions::new().with_explicit_roots_pem(&ca).unwrap())
            .proxy(proxy_from_env())
            .redirects(RedirectPolicy::None)
            .build()
            .unwrap();
        super::ws_resources::models_with_route(
            OpenAiCodexResponsesProvider::new(
                Some(format!("https://127.0.0.1:{port}/fixture")),
                vec![model(None)],
                Arc::new(client),
            ),
            bearer,
        )
    } else {
        super::ws_resources::models_with_bearer(format!("http://127.0.0.1:{port}/fixture"), bearer)
    };
    let (tx, mut commands) = tokio::sync::mpsc::channel(1);
    tokio::task::spawn_blocking(move || {
        for line in std::io::stdin().lock().lines() {
            let command: Command =
                serde_json::from_str(&line.expect("input line")).expect("fixture command");
            if tx.blocking_send(command).is_err() {
                break;
            }
        }
    });
    while let Some(command) = commands.recv().await {
        let report = tokio::time::timeout(Duration::from_secs(6), async {
            match command {
                Command::Call {
                    session,
                    transport,
                    input,
                    cancel_after_delta,
                } => observe_call(&models, session, transport, input, cancel_after_delta).await,
                Command::Cleanup { session } => {
                    let report = models.cleanup_session_resources(session.as_deref()).await;
                    match report {
                        Ok(report) => json!({"closed": report.closed_connections,
                            "cleared": report.cleared_fallback_sessions,
                            "cancelled": report.cancelled_generations}),
                        Err(error) => json!({"error": format!("{error:?}")}),
                    }
                }
            }
        })
        .await
        .expect("fixture command settled");
        println!("CODEX_REPLAY {report}");
        std::io::stdout().flush().unwrap();
    }
}
