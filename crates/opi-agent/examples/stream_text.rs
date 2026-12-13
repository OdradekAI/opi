use std::io::{Write, stdout};
use std::sync::Arc;

use opi_agent::{Agent, AgentEvent};
use opi_ai::http::HttpClient;
use opi_ai::providers::collection::{BuiltinOverrides, register_builtin};
use opi_ai::stream::AssistantStreamEvent;
use opi_ai::{AmbientAuthContext, Models};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let auth = Arc::new(AmbientAuthContext);
    let mut models = Models::new();
    models.set_auth_context(auth.clone());
    let mut overrides = BuiltinOverrides::default();
    if let Ok(base_url) = std::env::var("OPI_AGENT_EXAMPLE_BASE_URL") {
        overrides.base_urls.insert("anthropic".into(), base_url);
    }
    register_builtin(&mut models, auth, Arc::new(HttpClient::new()), &overrides)?;

    let mut agent = Agent::for_model(Arc::new(models), "anthropic:claude-sonnet-4-5")?;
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
        .prompt("Count from one to three.")
        .await
        .into_execution_result()?;
    listener.unsubscribe();
    Ok(())
}
