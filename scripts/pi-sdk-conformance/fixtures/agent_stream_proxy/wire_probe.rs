use std::io::{BufRead, Write};
use std::sync::{Arc, Mutex};

use futures_util::StreamExt;
use opi_agent::{Agent, AgentError, AgentEvent, AgentMessage};
use opi_ai::api::stream_proxy::PiStreamProxy;
use opi_ai::http::HttpClient;
use opi_ai::message::{InputContent, Message, UserMessage};
use opi_ai::provider::Request;
use opi_ai::transcript::{Context, normalize_context};
use opi_ai::{AuthProvenanceSource, AuthScheme, ChatStream, Models, StaticAuthResolver};
use serde_json::{Value, json};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let scenario = std::env::args().nth(1).expect("scenario");
    let url = std::env::var("OPI_PI_PROXY_URL")?;
    let token = std::env::var("OPI_PI_PROXY_TOKEN")?;
    let model_path = std::env::var("OPI_PI_MODEL_FILE")?;
    let options_path = std::env::var("OPI_PI_OPTIONS_FILE")?;
    let proxy = PiStreamProxy::new(
        &url,
        serde_json::from_slice(&std::fs::read(model_path)?)?,
        serde_json::from_slice(&std::fs::read(options_path)?)?,
        Arc::new(HttpClient::new()),
    )?;
    let model = proxy.model_spec();
    let mut models = Models::new();
    models.register_route(
        Box::new(proxy),
        Arc::new(StaticAuthResolver::new(AuthScheme::Bearer, token.into())),
        AuthProvenanceSource::Static,
        Default::default(),
    )?;
    if scenario.starts_with("agent_") {
        return observe_agent(models, model, &scenario).await;
    }
    let context = normalize_context(Context {
        system_prompt: Some("Fixture system".into()),
        messages: vec![Message::User(UserMessage {
            content: vec![InputContent::Text {
                text: "stream test".into(),
            }],
            timestamp_ms: 1,
        })],
        tools: Vec::new(),
    })?;
    let request = Request {
        projection: Default::default(),
        transport: Default::default(),
        model: model.clone(),
        context,
        max_tokens: None,
        temperature: None,
        sampling_params: None,
        thinking: Default::default(),
        stop_sequences: Vec::new(),
        metadata: None,
        cancel: Default::default(),
        timeout: None,
        extra_headers: Vec::new(),
        cache_retention: Default::default(),
        session_id: None,
        telemetry_context: None,
        callbacks: Default::default(),
    };
    let cancel = request.cancel.clone();
    let prepared = models.prepare_call(&model, request).await?;
    let mut stream = ChatStream::new(prepared.start_attempt()?).start();
    let mut events = Vec::new();
    while let Some(item) = stream.next().await {
        match item {
            Ok(event) => {
                let should_cancel = scenario == "cancel"
                    && matches!(event, opi_ai::AssistantStreamEvent::Start { .. });
                events.push(serde_json::to_value(event)?);
                if should_cancel {
                    cancel.cancel();
                }
            }
            Err(failure) => {
                events.push(json!({
                    "type": "error",
                    "cause": failure.cause().to_string(),
                }));
            }
        }
    }
    let result = match stream.result().await {
        Ok(message) => message,
        Err(failure) => failure.into_parts().0,
    };
    let output: Value = json!({"events": events, "result": result});
    println!("{output}");
    std::io::stdout().flush()?;
    acknowledge_peer(&scenario)?;
    Ok(())
}

fn acknowledge_peer(scenario: &str) -> std::io::Result<()> {
    if matches!(scenario, "cancel" | "agent_cancel") {
        // Keep the runtime alive until the peer has observed the disconnect.
        let mut acknowledgement = String::new();
        std::io::stdin().lock().read_line(&mut acknowledgement)?;
        assert_eq!(acknowledgement.trim(), "peer-closed");
    }
    Ok(())
}

async fn observe_agent(
    models: Models,
    model: String,
    scenario: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut agent = Agent::for_model(Arc::new(models), model)?;
    let control = agent.control_handle();
    let events = Arc::new(Mutex::new(Vec::new()));
    let should_cancel = scenario == "agent_cancel";
    agent.subscribe(Box::new({
        let control = control.clone();
        let events = events.clone();
        move |event| {
            assert!(control.is_running());
            events
                .lock()
                .unwrap()
                .push(serde_json::to_value(event).unwrap());
            if should_cancel
                && matches!(
                    event,
                    AgentEvent::MessageStart {
                        message: AgentMessage::Llm(Message::Assistant(_))
                    }
                )
            {
                control.abort();
            }
        }
    }));
    let outcome = if scenario == "agent_continue" {
        let mut state = agent.state_snapshot();
        state
            .context
            .push(AgentMessage::Llm(Message::User(UserMessage {
                content: vec![InputContent::Text {
                    text: "high level".into(),
                }],
                timestamp_ms: 1,
            })));
        agent.replace_state(state)?;
        agent.continue_from_context().await
    } else {
        agent.prompt("high level").await
    };
    assert!(!control.is_running());
    let status = match outcome.error() {
        None => "ok",
        Some(AgentError::Cancelled) => "cancelled",
        Some(AgentError::Provider(failure))
            if matches!(
                failure.provider_error(),
                opi_ai::provider::ProviderError::AuthFailed(_)
            ) =>
        {
            "forbidden"
        }
        error => panic!("unexpected Agent outcome: {error:?}"),
    };
    println!(
        "{}",
        json!({
            "events": &*events.lock().unwrap(), "status": status,
            "durable": agent.messages_snapshot(),
        })
    );
    std::io::stdout().flush()?;
    acknowledge_peer(scenario)?;
    Ok(())
}
