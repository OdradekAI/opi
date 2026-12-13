//! Agent consumer for the Pi 1.6.1 loopback comparison.

use std::sync::{Arc, Mutex};

use opi_agent::authority::RegisteredTool;
use opi_agent::tool::UpdateCallback;
use opi_agent::{
    Agent, AgentEvent, AgentHooks, AgentMessage, Tool, ToolDef, ToolError, ToolResult,
};
use opi_ai::api::ChatApi;
use opi_ai::api::stream_proxy::{PiStreamProxy, PiStreamProxyOptions};
use opi_ai::http::HttpClient;
use opi_ai::message::{InputContent, Message, UserMessage};
use opi_ai::provider::{EventStream, Request};
use opi_ai::stream::AssistantStreamEvent;
use opi_ai::transcript::{SystemMessage, SystemSection, ToolReference};
use opi_ai::types::ApiId;
use opi_ai::{
    AuthProvenanceSource, AuthScheme, ModelInfo, Models, Provider, ResolvedAuth, StaticAuthResolver,
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::common;

struct StandardHooks;

impl AgentHooks for StandardHooks {}

struct CustomApi {
    id: ApiId,
    transport: PiStreamProxy,
}

impl ChatApi<()> for CustomApi {
    fn api_id(&self) -> &ApiId {
        &self.id
    }

    fn provider_id(&self) -> &str {
        self.transport.id()
    }

    fn complete_record(&self) -> ModelInfo {
        self.transport.models()[0].clone()
    }

    fn simple_options(&self) {}

    fn skips_shared_request_preparation(&self, _: &ModelInfo) -> bool {
        true
    }

    fn stream_prepared(&self, request: Request, (): (), auth: ResolvedAuth) -> EventStream {
        self.transport.stream_prepared(request, auth)
    }
}

struct Declaration {
    name: String,
    description: String,
}

impl Tool for Declaration {
    fn definition(&self) -> ToolDef {
        ToolDef {
            name: self.name.clone(),
            description: self.description.clone(),
            input_schema: json!({"type": "object", "properties": {}}),
            constrained_sampling: None,
        }
    }

    fn execute(
        &self,
        _call_id: &str,
        _args: Value,
        _cancel: CancellationToken,
        _update: Option<UpdateCallback>,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<ToolResult, ToolError>> + Send>> {
        panic!("fixture tools are declaration-only");
    }
}

fn registrations(tools: &Value) -> Vec<RegisteredTool> {
    let tools = tools.as_array().map(Vec::as_slice).unwrap_or_default();
    common::registrations_from(
        tools
            .iter()
            .map(|tool| -> Box<dyn Tool> {
                let name = tool["name"].as_str().unwrap().to_owned();
                let description = tool["description"].as_str().unwrap().to_owned();
                Box::new(Declaration { name, description })
            })
            .collect(),
    )
}

fn fixture_user(text: &str) -> AgentMessage {
    AgentMessage::Llm(Message::User(UserMessage {
        content: vec![InputContent::Text { text: text.into() }],
        timestamp_ms: 2,
    }))
}

fn fixture_system() -> AgentMessage {
    AgentMessage::Llm(Message::System(SystemMessage {
        content: "Extra instructions.".into(),
        sections: vec![SystemSection {
            name: "fixture".into(),
            value: Some("<fixture>value</fixture>".into()),
        }],
        tools_added: vec![
            Declaration {
                name: "unregistered".into(),
                description: "Unregistered declaration".into(),
            }
            .definition(),
        ],
        tools_removed: vec![ToolReference {
            name: "beta".into(),
        }],
        timestamp_ms: 1,
    }))
}

fn observed_frame(event: &AgentEvent) -> Option<&'static str> {
    match event {
        AgentEvent::MessageStart {
            message: AgentMessage::Llm(Message::Assistant(_)),
        } => Some("start"),
        AgentEvent::MessageUpdate {
            assistant_event, ..
        } => match assistant_event.as_ref() {
            AssistantStreamEvent::TextStart { .. } => Some("text_start"),
            AssistantStreamEvent::TextDelta { .. } => Some("text_delta"),
            AssistantStreamEvent::TextEnd { .. } => Some("text_end"),
            _ => None,
        },
        _ => None,
    }
}

#[tokio::test]
async fn pending_system_advertises_only_registered_tools_before_dispatch() {
    let provider =
        opi_ai::test_support::MockProvider::new("mock", vec![super::text_stream("reply")]);
    let calls = provider.call_log_handle();
    let mut agent = super::mock_agent(provider);
    agent
        .set_tools(
            registrations(&json!([{"name": "beta", "description": "Beta fixture"}])),
            common::permissive_authorizer(),
        )
        .unwrap();
    let delivered = Arc::new(Mutex::new(Vec::new()));
    agent.subscribe(Box::new({
        let calls = calls.clone();
        let delivered = delivered.clone();
        move |event| {
            if let AgentEvent::MessageEnd {
                message: AgentMessage::Llm(Message::System(system)),
            } = event
            {
                assert!(
                    calls.lock().unwrap().is_empty(),
                    "declaration precedes dispatch"
                );
                delivered.lock().unwrap().push(system.clone());
            }
        }
    }));
    let history = agent
        .prompt_messages(vec![fixture_system(), fixture_user("question")])
        .await
        .into_execution_result()
        .unwrap();
    let AgentMessage::Llm(Message::System(system)) = &history[0] else {
        panic!("expected the reconciled pending system message");
    };
    assert_eq!(system.timestamp_ms, 1);
    assert_eq!(system.content, "Extra instructions.");
    assert_eq!(
        system.sections[0].value.as_deref(),
        Some("<fixture>value</fixture>")
    );
    assert_eq!(system.tools_added[0].name, "beta");
    assert!(system.tools_removed.is_empty());
    assert_eq!(
        delivered.lock().unwrap().as_slice(),
        std::slice::from_ref(system)
    );
    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].context.messages().first(),
        Some(&Message::System(system.clone()))
    );
    assert_eq!(
        opi_ai::transcript::get_current_tools(calls[0].context.messages()),
        system.tools_added
    );
}

#[tokio::test]
async fn declaration_listener_steering_is_in_the_first_request() {
    let provider =
        opi_ai::test_support::MockProvider::new("mock", vec![super::text_stream("reply")]);
    let calls = provider.call_log_handle();
    let mut agent = super::mock_agent(provider);
    agent
        .set_tools(
            registrations(&json!([{"name": "alpha", "description": "Alpha fixture"}])),
            common::permissive_authorizer(),
        )
        .unwrap();
    let control = agent.control_handle();
    agent.subscribe(Box::new(move |event| {
        if matches!(
            event,
            AgentEvent::MessageEnd { message: AgentMessage::Llm(Message::System(system)) }
            if system.tools_added.iter().any(|tool| tool.name == "alpha")
        ) {
            control.steer("queued by declaration".into());
        }
    }));
    agent.prompt("first").await.into_execution_result().unwrap();

    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    let messages = calls[0].context.messages();
    let [
        Message::System(system),
        Message::User(prompt),
        Message::User(steering),
    ] = messages
    else {
        panic!("expected the declaration, prompt, and steering together");
    };
    assert_eq!(system.tools_added[0].name, "alpha");
    assert_eq!(
        prompt.content,
        vec![InputContent::Text {
            text: "first".into()
        }]
    );
    assert_eq!(
        steering.content,
        vec![InputContent::Text {
            text: "queued by declaration".into()
        }]
    );
}

#[tokio::test]
async fn rejected_new_tool_declaration_does_not_poison_retry_history() {
    let provider =
        opi_ai::test_support::MockProvider::new("mock", vec![super::text_stream("reply")]);
    let calls = provider.call_log_handle();
    let mut agent = super::mock_agent(provider);
    let tools = json!([{"name": "beta", "description": "Beta fixture"}]);
    let mut invalid = registrations(&tools);
    invalid[0].definition.input_schema = json!({"pattern": "["});
    agent
        .set_tools(invalid, common::permissive_authorizer())
        .unwrap();
    let run = agent.prompt("question").await;
    assert!(run.error().is_some());
    assert!(calls.lock().unwrap().is_empty());
    assert!(matches!(
        agent.messages_snapshot().as_slice(),
        [AgentMessage::Llm(Message::User(_))]
    ));

    agent
        .set_tools(registrations(&tools), common::permissive_authorizer())
        .unwrap();
    agent
        .retry_last_turn()
        .await
        .into_execution_result()
        .unwrap();
    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        opi_ai::transcript::get_current_tools(calls[0].context.messages())[0].name,
        "beta"
    );
}

#[tokio::test]
#[ignore = "run with replay_agent_public.py and the fixed Pi release"]
async fn observe_agent_contract() {
    let input: Value =
        serde_json::from_str(&std::env::var("OPI_PAIRED_AGENT_INPUT").unwrap()).unwrap();
    let endpoint = input["endpoint"].as_str().unwrap();
    let client = Arc::new(HttpClient::new());
    let proxy = PiStreamProxy::new(
        endpoint,
        input["model"].clone(),
        PiStreamProxyOptions {
            transport: Some("auto".into()),
            ..Default::default()
        },
        client.clone(),
    );
    let proxy = match proxy {
        Ok(proxy) => proxy,
        Err(error) => {
            println!("AGENT_PAIR {}", json!({"setupError": error.to_string()}));
            return;
        }
    };
    let model = proxy.model_spec();
    let mut models = Models::new();
    let case = &input["case"];
    let resolver = Arc::new(StaticAuthResolver::new(
        AuthScheme::Bearer,
        "fixture-token".into(),
    ));
    if case["registered"] == true {
        models
            .register_chat_api_route(
                Arc::new(CustomApi {
                    id: ApiId::new(input["model"]["api"].as_str().unwrap()),
                    transport: proxy,
                }),
                resolver,
                AuthProvenanceSource::Static,
            )
            .unwrap();
    } else {
        models
            .register_route(
                Box::new(proxy),
                resolver,
                AuthProvenanceSource::Static,
                Default::default(),
            )
            .unwrap();
    }
    let mut agent = Agent::new(
        Arc::new(models),
        registrations(&case["initialTools"]),
        Some(common::permissive_authorizer()),
        model,
        case["systemPrompt"].as_str().map(str::to_owned),
        Default::default(),
        Default::default(),
        Box::new(StandardHooks),
    )
    .unwrap();
    let initial = agent.messages_snapshot();
    let events = Arc::new(Mutex::new(Vec::new()));
    agent.subscribe_async({
        let events = events.clone();
        let endpoint = endpoint.to_owned();
        let pace = input["pace"] == true;
        move |event, _| {
            events.lock().unwrap().push(event.as_ref().clone());
            let client = client.clone();
            let ack = observed_frame(&event)
                .filter(|_| pace)
                .map(|frame| format!("{endpoint}/observed/{frame}"));
            async move {
                if let Some(url) = ack {
                    let response = client.client().get(url).send().await.unwrap();
                    assert_eq!(response.status(), 204);
                }
            }
        }
    });
    let mut rounds = Vec::new();
    for step in case["steps"].as_array().unwrap() {
        if step["reload"] == true {
            let mut state = agent.state_snapshot();
            let stored = serde_json::to_vec(&state.context).unwrap();
            state.context = serde_json::from_slice(&stored).unwrap();
            agent.replace_state(state).unwrap();
        }
        if let Some(tools) = step.get("tools") {
            agent
                .set_tools(registrations(tools), common::permissive_authorizer())
                .unwrap();
        }
        let text = step["prompt"].as_str().unwrap();
        let outcome = if step["pendingSystem"] == true {
            agent
                .prompt_messages(vec![fixture_system(), fixture_user(text)])
                .await
        } else if step["continue"] == true {
            let mut state = agent.state_snapshot();
            state.context.push(fixture_user(text));
            agent.replace_state(state).unwrap();
            agent.continue_from_context().await
        } else {
            agent.prompt(text).await
        };
        rounds.push(json!({
            "events": std::mem::take(&mut *events.lock().unwrap()),
            "history": agent.messages_snapshot(),
            "failed": outcome.error().is_some(),
        }));
    }
    println!(
        "AGENT_PAIR {}",
        json!({"initial": initial, "rounds": rounds})
    );
}
