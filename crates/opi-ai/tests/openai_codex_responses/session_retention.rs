//! Release observer for the same public SDK script run against published Pi.

use std::time::Duration;

use opi_ai::message::assistant_content_text;
use opi_ai::provider::TransportPreference;
use opi_ai::test_support::faux::{FauxOptions, FauxProvider, faux_assistant_message, faux_text};
use opi_ai::{ChatModelRecord, Models, SimpleOptions};
use serde_json::{Value, json};

use super::ws_resources::models_with;
use super::*;

fn history(turn: usize) -> opi_ai::transcript::TranscriptContext {
    opi_ai::transcript::normalize_context(opi_ai::transcript::Context {
        system_prompt: None,
        messages: (1..=turn)
            .map(|index| {
                Message::User(UserMessage {
                    content: vec![InputContent::Text {
                        text: format!("turn-{index}"),
                    }],
                    timestamp_ms: 0,
                })
            })
            .collect(),
        tools: Vec::new(),
    })
    .unwrap()
}

async fn observe_reply(
    models: &Models,
    model: ChatModelRecord,
    session: &str,
    turn: usize,
    is_faux: bool,
    disabled: bool,
) -> Value {
    let mut request = request();
    request.context = history(turn);
    request.session_id = Some(session.to_owned());
    request.transport = TransportPreference::WebsocketCached;
    request.cache_retention = if disabled {
        CacheRetention::Disabled
    } else {
        CacheRetention::default()
    };
    let mut stream = models.stream_simple(model, request, SimpleOptions::default());
    let mut events = Vec::new();
    while let Some(event) = stream.next().await {
        let kind = match event.unwrap() {
            AssistantStreamEvent::Start { .. } => "start",
            AssistantStreamEvent::TextStart { .. } => "text_start",
            AssistantStreamEvent::TextDelta { .. } => "text_delta",
            AssistantStreamEvent::TextEnd { .. } => "text_end",
            AssistantStreamEvent::Done { .. } => "done",
            other => panic!("unexpected retention event {other:?}"),
        };
        events.push(kind);
    }
    let reply = stream.result_after_cleanup().await.unwrap();
    assert_eq!(reply.stop_reason, StopReason::Stop);
    let usage = reply.usage;
    json!({
        "events": events, "text": assistant_content_text(&reply.content),
        "id": reply.response_id, "input": usage.input_tokens, "output": usage.output_tokens,
        "read": usage.cache_read_tokens, "write": usage.cache_write_tokens,
        "faux": is_faux,
    })
}

#[tokio::test]
#[ignore = "paired retention observer needs the external loopback peer and plan"]
async fn observe_retention() {
    let base = std::env::var("OPI_RETENTION_PEER").unwrap();
    let plan = std::fs::read(std::env::var_os("OPI_RETENTION_PLAN").unwrap()).unwrap();
    let plan: Value = serde_json::from_slice(&plan).unwrap();
    let mut faux_models = Models::new();
    let faux = FauxProvider::new(FauxOptions {
        token_size: (Some(5), Some(5)),
        ..FauxOptions::default()
    });
    faux.register(&mut faux_models).unwrap();
    let codex = models_with(base.clone());
    let codex_model = ChatModelRecord::new("openai-codex", model(None));
    let control = reqwest::Client::new();
    let mut trace = Vec::new();
    let (stop_clock, clock_wait) = std::sync::mpsc::channel();
    // Keep logical Tokio time frozen while the real peer handles IO.
    let mut watchdog = tokio::task::spawn_blocking(move || {
        let _ = clock_wait.recv_timeout(Duration::from_secs(90));
    });
    tokio::time::pause();
    tokio::select! {
        _ = &mut watchdog => panic!("retention run timed out"),
        () = async {
            for step in plan.as_array().unwrap() {
                let key = step["key"].as_str().unwrap();
                let is_faux = step["sdk"] == "faux";
                let models = if is_faux { &faux_models } else { &codex };
                let session = step["session"].as_str();
                let value = match step["op"].as_str().unwrap() {
                    "call" => {
                        if is_faux {
                            faux.append_responses([faux_assistant_message([faux_text("ok")]).into()]);
                        }
                        observe_reply(models,
                            if is_faux { faux.default_model() } else { codex_model.clone() },
                            session.unwrap(), step["turn"].as_u64().unwrap() as usize, is_faux,
                            step["disabled"] == true,
                        ).await
                    }
                    "cleanup" => {
                        let report = models.cleanup_session_resources(session).await.unwrap();
                        json!({"closed": report.closed_connections, "fallback": report.cleared_fallback_sessions,
                            "cancelled": report.cancelled_generations})
                    }
                    "advance" => {
                        tokio::time::advance(Duration::from_millis(step["ms"].as_u64().unwrap())).await;
                        Value::Null
                    }
                    "peer" => {
                        // Let the peer observe Close after the timer tick without advancing SDK time.
                        tokio::task::spawn_blocking(|| std::thread::sleep(Duration::from_millis(25)))
                            .await.unwrap();
                        control.get(format!("{base}/observe")).send().await.unwrap()
                            .error_for_status().unwrap().json::<Value>().await.unwrap()
                    }
                    "reset-pi-debug" => Value::Null,
                    other => panic!("unexpected fixture action {other}"),
                };
                trace.push(json!([key, value]));
            }
        } => {}
    };
    stop_clock.send(()).unwrap();
    watchdog.await.unwrap();
    println!("OPI_RETENTION_TRACE={}", json!(trace));
}
