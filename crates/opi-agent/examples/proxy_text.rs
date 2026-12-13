use std::io::{Write, stdout};
use std::sync::Arc;

use opi_agent::{Agent, AgentEvent};
use opi_ai::api::stream_proxy::{PiStreamProxy, PiStreamProxyOptions};
use opi_ai::http::HttpClient;
use opi_ai::{AssistantStreamEvent, AuthProvenanceSource, AuthScheme, Models, StaticAuthResolver};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let url = std::env::var("OPI_PI_PROXY_URL")?;
    let token = std::env::var("OPI_PI_PROXY_TOKEN")?;
    let model_path = std::env::var("OPI_PI_MODEL_FILE")?;
    let model = serde_json::from_slice(&std::fs::read(model_path)?)?;
    let proxy = PiStreamProxy::new(
        &url,
        model,
        PiStreamProxyOptions::default(),
        Arc::new(HttpClient::new()),
    )?;
    let model_spec = proxy.model_spec();
    let mut models = Models::new();
    models.register_route(
        Box::new(proxy),
        Arc::new(StaticAuthResolver::new(AuthScheme::Bearer, token.into())),
        AuthProvenanceSource::Static,
        Default::default(),
    )?;

    let mut agent = Agent::for_model(Arc::new(models), model_spec)?;
    let listener = agent.subscribe(Box::new(|event| match event {
        AgentEvent::MessageUpdate {
            assistant_event, ..
        } => {
            if let AssistantStreamEvent::TextDelta { delta, .. } = assistant_event.as_ref() {
                print!("{delta}");
                stdout().flush().expect("flush text delta");
            }
        }
        AgentEvent::AgentEnd { .. } => println!("\nAgent finished"),
        _ => {}
    }));
    agent
        .prompt("Say hello through the proxy.")
        .await
        .into_execution_result()?;
    listener.unsubscribe();
    Ok(())
}
