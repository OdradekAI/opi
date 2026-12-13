use std::future::Future;
use std::io::{Write, stdout};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use opi_agent::authority::{
    AuthorizationDecision, AuthorizationError, CapabilityIdentity, RegisteredTool, RegistrationId,
    ToolAuthorizationRequest, ToolAuthorizer, ToolOrigin,
};
use opi_agent::evidence::{PermissionReference, PermissionScope, PolicyReference};
use opi_agent::tool::{UpdateCallback, result};
use opi_agent::{Agent, AgentEvent, Tool, ToolDef, ToolError, ToolResult};
use opi_ai::http::HttpClient;
use opi_ai::message::OutputContent;
use opi_ai::providers::collection::{BuiltinOverrides, register_builtin};
use opi_ai::stream::AssistantStreamEvent;
use opi_ai::{AmbientAuthContext, Models};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

struct Double(Arc<AtomicUsize>);

impl Tool for Double {
    fn definition(&self) -> ToolDef {
        ToolDef {
            name: "double".into(),
            description: "Return twice an integer".into(),
            input_schema: json!({
                "type": "object",
                "properties": {"n": {"type": "integer", "minimum": -1000000, "maximum": 1000000}},
                "required": ["n"],
                "additionalProperties": false
            }),
            constrained_sampling: None,
        }
    }

    fn execute(
        &self,
        _call_id: &str,
        args: Value,
        _cancel: CancellationToken,
        _update: Option<UpdateCallback>,
    ) -> Pin<Box<dyn Future<Output = Result<ToolResult, ToolError>> + Send>> {
        let calls = self.0.clone();
        Box::pin(async move {
            let n = args["n"].as_i64().ok_or_else(|| {
                ToolError::ExecutionFailed("double requires a validated integer".into())
            })?;
            calls.fetch_add(1, Ordering::Relaxed);
            let text = (n * 2).to_string();
            Ok(result::ok(vec![OutputContent::Text { text }], json!({})))
        })
    }
}

struct DoublePolicy {
    allow: bool,
    registration: RegistrationId,
    capability: CapabilityIdentity,
}

impl ToolAuthorizer for DoublePolicy {
    fn authorize(
        &self,
        request: ToolAuthorizationRequest,
        _cancel: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<AuthorizationDecision, AuthorizationError>> + Send>>
    {
        let allowed = self.allow
            && request.registration_id == self.registration
            && request.capability == self.capability;
        Box::pin(async move {
            if allowed {
                Ok(AuthorizationDecision::Allow {
                    policy_ref: PolicyReference::new("example-policy").expect("static reference"),
                    permission_ref: PermissionReference::new("example-double")
                        .expect("static reference"),
                    permission_scope: PermissionScope::new("example-double").expect("static scope"),
                    scoped_grant_ref: None,
                    registration_id: request.registration_id,
                    capability: request.capability,
                    evidence_health_generation: request.evidence_health.generation(),
                })
            } else {
                Ok(AuthorizationDecision::Deny {
                    stable_code: "example_denied".into(),
                    redacted_reason: "The application did not authorize this tool.".into(),
                })
            }
        })
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let allow = match std::env::args().nth(1).as_deref() {
        Some("--allow") => true,
        Some("--deny") => false,
        _ => return Err("pass --allow or --deny".into()),
    };
    let auth = Arc::new(AmbientAuthContext);
    let mut models = Models::new();
    models.set_auth_context(auth.clone());
    let mut overrides = BuiltinOverrides::default();
    if let Ok(base_url) = std::env::var("OPI_AGENT_EXAMPLE_BASE_URL") {
        overrides.base_urls.insert("anthropic".into(), base_url);
    }
    register_builtin(&mut models, auth, Arc::new(HttpClient::new()), &overrides)?;

    let mut agent = Agent::for_model(Arc::new(models), "anthropic:claude-sonnet-4-5")?;
    let executions = Arc::new(AtomicUsize::new(0));
    let tool = Arc::new(Double(executions.clone()));
    let definition = tool.definition();
    let registration = RegistrationId::new("example-double");
    let capability = CapabilityIdentity::new("example.math.double")?;
    agent.set_tools(
        vec![RegisteredTool::new(
            registration.clone(),
            definition.name.clone(),
            ToolOrigin::Embedder {
                embedder_id: "agent-example".into(),
            },
            capability.clone(),
            definition,
            tool,
        )],
        Arc::new(DoublePolicy {
            allow,
            registration,
            capability,
        }),
    )?;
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
        .prompt("Use the double tool to double 21.")
        .await
        .into_execution_result()?;
    listener.unsubscribe();
    println!("executions={}", executions.load(Ordering::Relaxed));
    Ok(())
}
