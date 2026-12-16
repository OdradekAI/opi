//! External release-linked consumer of Models, Faux and Agent.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{Stream, StreamExt};
use opi_agent::authority::{
    AuthorizationDecision, AuthorizationError, ToolAuthorizationRequest, ToolAuthorizer,
};
use opi_agent::hooks::{FinishTurnContext, TurnDecision};
use opi_agent::loop_types::InferenceConfig;
use opi_agent::{
    Agent, AgentError, AgentEvent, AgentHooks, AgentMessage, AgentRequestOptions, Tool, ToolError,
    ToolResult,
};
use opi_ai::auth::{AuthScheme, ResolvedAuth, StaticAuthResolver};
use opi_ai::message::{
    AssistantContent, AssistantMessage, InputContent, Message, OutputContent, ToolDef, UserMessage,
    assistant_content_text, output_content_text,
};
use opi_ai::provider::operation::{DeferredCancelCall, DeferredFetchCall};
use opi_ai::provider::{CacheRetention, EventStream, Request};
use opi_ai::stream::{AssistantStreamEvent, CallFailure, StopReason};
use opi_ai::test_support::faux::{
    FauxModelDefinition, FauxOptions, FauxProvider, FauxResponse, faux_assistant_message,
    faux_text, faux_tool_call,
};
use opi_ai::transcript::{Context, normalize_context};
use opi_ai::types::deferred::DeferredHandle;
use opi_ai::{ApiId, ApiKind, AuthProvenanceSource, ChatApi, ModelInfo, Models, RequestCallbacks};
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

#[allow(dead_code)]
#[path = "../../../../../crates/opi-agent/tests/common/mod.rs"]
mod common;

type Trace = Arc<Mutex<Vec<Value>>>;

fn string(value: &Value) -> &str {
    value.as_str().unwrap()
}

fn push(trace: &Trace, value: Value) {
    trace.lock().unwrap().push(value);
}

fn seen(trace: &Trace) -> Vec<Value> {
    trace.lock().unwrap().clone()
}

fn stop(reason: StopReason) -> &'static str {
    match reason {
        StopReason::ToolUse => "toolUse",
        other => other.as_str(),
    }
}

fn handle(value: &DeferredHandle) -> Value {
    json!([
        value.provider,
        value.model_id,
        value.api,
        value.poll_after_ms
    ])
}

fn assistant(message: &AssistantMessage) -> Value {
    let calls: Vec<_> = message
        .content
        .iter()
        .filter_map(|block| {
            let AssistantContent::ToolCall { tool_call } = block else {
                return None;
            };
            let arguments: Value = serde_json::from_str(&tool_call.arguments).unwrap();
            Some(json!([tool_call.id, tool_call.name, arguments]))
        })
        .collect();
    let handle = message.deferred.as_deref().map(handle);
    let error = message.error_message.as_ref().map(|reason| {
        if reason.contains("Unknown faux deferred response") {
            "unknown"
        } else if reason.contains("was cancelled") {
            "cancelled-job"
        } else {
            "other"
        }
    });
    let ApiKind::Custom(api) = &message.api else {
        panic!("expected fixture API, observed {:?}", message.api);
    };
    json!([
        message.provider,
        message.model,
        api,
        stop(message.stop_reason),
        assistant_content_text(&message.content),
        calls,
        handle,
        error
    ])
}

fn message(value: &Message) -> Value {
    match value {
        Message::Assistant(value) => {
            let result = assistant(value);
            let mut row = vec![json!("assistant")];
            row.extend_from_slice(&result.as_array().unwrap()[1..6]);
            json!(row)
        }
        Message::System(value) => json!([
            "system",
            value
                .tools_added
                .iter()
                .map(|t| &t.name)
                .collect::<Vec<_>>()
        ]),
        Message::ToolResult(value) => json!([
            "result",
            value.tool_call_id,
            value.tool_name,
            output_content_text(&value.content),
            value.is_error
        ]),
        Message::User(value) => json!([
            "user",
            value
                .content
                .iter()
                .filter_map(|block| {
                    if let InputContent::Text { text } = block {
                        Some(text.as_str())
                    } else {
                        None
                    }
                })
                .collect::<String>()
        ]),
        other => panic!("unexpected fixture message {other:?}"),
    }
}

fn history(values: &[Message]) -> Vec<Value> {
    values.iter().map(message).collect()
}

fn llm(value: &AgentMessage) -> &Message {
    match value {
        AgentMessage::Llm(value) => value,
        _ => panic!("expected fixture message from the model transcript"),
    }
}

fn route(provider: &str, id: &str) -> String {
    format!("{provider}:{id}")
}

fn request(model: String, prompt: &str) -> Request {
    Request {
        model,
        projection: Default::default(),
        context: normalize_context(Context {
            messages: vec![Message::User(UserMessage {
                content: vec![InputContent::Text {
                    text: prompt.into(),
                }],
                timestamp_ms: 0,
            })],
            ..Default::default()
        })
        .unwrap(),
        max_tokens: None,
        temperature: None,
        sampling_params: None,
        thinking: Default::default(),
        stop_sequences: vec![],
        metadata: None,
        cancel: CancellationToken::new(),
        timeout: None,
        extra_headers: vec![],
        cache_retention: CacheRetention::Disabled,
        session_id: None,
        callbacks: Default::default(),
        telemetry_context: None,
        transport: Default::default(),
    }
}

fn provider(fixture: &Value, pending_fetches: u64) -> FauxProvider {
    let models = fixture["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|record| {
            let mut model = FauxModelDefinition::new(string(&record["id"]));
            model.max_tokens = record["maxTokens"].as_u64().unwrap();
            model
        })
        .collect();
    FauxProvider::new(FauxOptions {
        models,
        provider: Some(string(&fixture["provider"]).to_owned()),
        api: Some(ApiId::new(string(&fixture["api"]))),
        pending_fetches,
        poll_after_ms: fixture["pollAfterMs"].as_u64(),
        token_size: (Some(4), Some(4)),
        tokens_per_second: Some(4000.0),
        ..Default::default()
    })
}

fn setup(fixture: &Value, pending: Option<u64>) -> (Models, FauxProvider) {
    let faux = provider(
        fixture,
        pending.unwrap_or_else(|| fixture["pendingFetches"].as_u64().unwrap()),
    );
    let mut models = Models::new();
    faux.register(&mut models).unwrap();
    (models, faux)
}

fn reply(name: &str) -> AssistantMessage {
    faux_assistant_message([faux_text(name)])
}

fn stats(faux: &FauxProvider) -> Value {
    let state = faux.state();
    json!([
        state.call_count,
        state.deferred_fetch_count,
        state.cancelled_deferred.len(),
        faux.pending_response_count()
    ])
}

fn response(trace: &Trace, phase: &str, model: &str) -> RequestCallbacks {
    let (trace, phase, model) = (trace.clone(), phase.to_owned(), model.to_owned());
    RequestCallbacks::new().with_on_response(Arc::new(move |status, headers| {
        push(&trace, json!([phase, status, headers.len(), model]));
        Ok(())
    }))
}

struct Observation {
    events: Vec<String>,
    result: AssistantMessage,
}

impl Observation {
    fn row(&self) -> Value {
        json!([self.events, assistant(&self.result)])
    }

    fn handle(&self) -> &DeferredHandle {
        self.result.deferred.as_deref().unwrap()
    }
}

async fn drain<S>(stream: &mut S, abort_after_start: Option<&CancellationToken>) -> Observation
where
    S: Stream<Item = Result<AssistantStreamEvent, CallFailure>> + Unpin,
{
    let mut events = vec![];
    let mut result = None;
    while let Some(event) = stream.next().await {
        let name = match event {
            Ok(AssistantStreamEvent::Start { .. }) => {
                if let Some(token) = abort_after_start {
                    token.cancel();
                }
                "start"
            }
            Ok(AssistantStreamEvent::TextStart { .. }) => "text_start",
            Ok(AssistantStreamEvent::TextDelta { .. }) => "text_delta",
            Ok(AssistantStreamEvent::TextEnd { .. }) => "text_end",
            Ok(AssistantStreamEvent::ToolCallStart { .. }) => "toolcall_start",
            Ok(AssistantStreamEvent::ToolCallDelta { .. }) => "toolcall_delta",
            Ok(AssistantStreamEvent::ToolCallEnd { .. }) => "toolcall_end",
            Ok(AssistantStreamEvent::Done { reason, message }) => {
                assert!(result.replace(message).is_none());
                events.push(format!("done:{}", stop(reason)));
                continue;
            }
            Err(failure) => {
                events.push(format!("error:{}", stop(failure.message().stop_reason)));
                assert!(result.replace(failure.message().clone()).is_none());
                continue;
            }
            Ok(other) => panic!("fixture emitted an unexpected event {other:?}"),
        };
        events.push(name.to_owned());
    }
    Observation {
        events,
        result: result.expect("one terminal per call"),
    }
}

async fn fetch(models: &Models, handle: &DeferredHandle, call: DeferredFetchCall) -> Observation {
    let mut stream = models.stream_deferred(handle, call);
    let observed = drain(&mut stream, None).await;
    let after_cleanup = stream.result_after_cleanup().await;
    let terminal = match &after_cleanup {
        Ok(result) => result,
        Err(failure) => failure.message(),
    };
    assert_eq!(terminal, &observed.result);
    observed
}

async fn dispatch(fixture: &Value) -> Value {
    let (models, faux) = setup(fixture, None);
    let phases = Trace::default();
    let factories = Trace::default();
    faux.set_responses(faux.models().iter().map(|model| {
        let (id, factories) = (model.id.clone(), factories.clone());
        FauxResponse::factory(move |call| async move {
            push(
                &factories,
                json!([
                    id,
                    call.model.id,
                    call.model.capabilities.max_output_tokens,
                    history(call.request.context.messages()),
                    call.request.temperature,
                    call.request.max_tokens,
                    call.request.session_id
                ]),
            );
            Ok(reply(&format!("ready-{id}")))
        })
    }));
    let mut starts = vec![];
    for (index, model) in faux.models().iter().enumerate() {
        let config = &fixture["models"][index];
        // Exercise both canonical and bare model selection at the SDK boundary.
        let target = if index == 0 {
            route(faux.provider_id(), &model.id)
        } else {
            model.id.clone()
        };
        let mut request = request(target, &format!("input-{}", model.id));
        request.temperature = config["temperature"].as_f64();
        request.max_tokens = config["limit"].as_u64();
        request.session_id = Some(format!("session-{}", model.id));
        let trace = phases.clone();
        request.callbacks = response(&phases, &format!("submit-{}", model.id), &model.id)
            .with_on_payload(Arc::new(move |_| {
                push(&trace, json!("unexpected-payload"));
                Ok(None)
            }));
        let mut stream = models.stream_deferred_submit(faux.api_id(), request);
        starts.push(drain(&mut stream, None).await);
    }
    let handles: Vec<DeferredHandle> = starts
        .iter()
        .map(|row| serde_json::from_str(&serde_json::to_string(row.handle()).unwrap()).unwrap())
        .collect();
    let before_fetch = json!([stats(&faux), seen(&factories).len()]);
    let mut fetches = vec![];
    let mut same = vec![];
    for (i, wait_ms) in [(1, 0), (0, 50), (1, 50), (0, 0), (1, 0)] {
        let handle = &handles[i];
        assert!(models.validate_deferred_handle(handle, None).is_ok());
        let observed = fetch(
            &models,
            handle,
            DeferredFetchCall {
                wait_ms,
                callbacks: response(
                    &phases,
                    &format!("fetch-{}", fetches.len()),
                    &handle.model_id,
                ),
                ..Default::default()
            },
        )
        .await;
        if let Some(returned) = &observed.result.deferred {
            same.push(returned.as_ref() == handle);
        }
        fetches.push(observed.row());
    }
    let ready = models
        .fetch_deferred(&handles[1], Default::default())
        .await
        .unwrap();
    let catalog: Vec<_> = faux
        .models()
        .iter()
        .map(|model| {
            let route = models.get_model(faux.provider_id(), &model.id).unwrap();
            json!([
                route.id,
                route.api_id().unwrap(),
                route.capabilities.max_output_tokens
            ])
        })
        .collect();
    json!({"catalog":catalog,"submit":starts.iter().map(Observation::row).collect::<Vec<_>>(),
        "distinct":handles[0].id != handles[1].id,"beforeFetch":before_fetch,"sameHandles":same,
        "fetches":fetches,"ready":assistant(&ready),"phases":seen(&phases),"factories":seen(&factories),"stats":stats(&faux)})
}

async fn cancellation(fixture: &Value) -> Value {
    let (models, faux) = setup(fixture, None);
    let [a, b] = [&faux.models()[0].id, &faux.models()[1].id];
    let phases = Trace::default();
    let factories = Trace::default();
    faux.set_responses([a, b].map(|model| {
        let (id, factories) = (model.clone(), factories.clone());
        FauxResponse::factory(move |_| async move {
            push(&factories, json!(id));
            Ok(reply(&format!("ready-{id}")))
        })
    }));
    let first = models
        .submit_deferred(faux.api_id(), request(route(faux.provider_id(), a), "a"))
        .await
        .unwrap();
    let token = CancellationToken::new();
    let mut req = request(route(faux.provider_id(), b), "b");
    req.cancel = token.clone();
    let started = drain(
        &mut models.stream_deferred_submit(faux.api_id(), req),
        Some(&token),
    )
    .await;
    let ha = first.deferred.as_deref().unwrap();
    let hb = started.handle();
    let pre = CancellationToken::new();
    pre.cancel();
    let local = fetch(
        &models,
        ha,
        DeferredFetchCall {
            cancel: pre,
            callbacks: response(&phases, "pre-aborted-fetch", a),
            ..Default::default()
        },
    )
    .await;
    let found = fetch(
        &models,
        ha,
        DeferredFetchCall {
            wait_ms: 50,
            ..Default::default()
        },
    )
    .await;
    let after_local = fetch(&models, ha, Default::default()).await;
    let forged = DeferredHandle {
        model_id: a.clone(),
        ..hb.clone()
    };
    let wrong = fetch(
        &models,
        &forged,
        DeferredFetchCall {
            callbacks: response(&phases, "sibling-lookup", a),
            ..Default::default()
        },
    )
    .await;
    let rejected = models
        .cancel_deferred(
            &forged,
            DeferredCancelCall {
                callbacks: response(&phases, "sibling-cancel", a),
                ..Default::default()
            },
        )
        .await
        .is_err();
    let after_forged = fetch(&models, hb, Default::default()).await;
    models
        .cancel_deferred(
            hb,
            DeferredCancelCall {
                callbacks: response(&phases, "cancel-b", b),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    models
        .cancel_deferred(hb, Default::default())
        .await
        .unwrap();
    let missing = DeferredHandle {
        id: "missing-job".into(),
        ..hb.clone()
    };
    models
        .cancel_deferred(&missing, Default::default())
        .await
        .unwrap();
    let after_remote = fetch(&models, hb, Default::default()).await;
    let after_other = fetch(&models, ha, Default::default()).await;
    json!({"started":started.row(),"local":local.row(),"found":found.row(),"afterLocal":after_local.row(),
        "wrongLookup":wrong.row(),"rejected":rejected,"afterForged":after_forged.row(),"afterRemote":after_remote.row(),
        "afterOtherCancel":after_other.row(),"phases":seen(&phases),"factories":seen(&factories),"stats":stats(&faux)})
}

async fn owner(fixture: &Value) -> Value {
    let (mut models, faux) = setup(fixture, None);
    let b = faux.models()[1].id.clone();
    let calls = Trace::default();
    let logged = calls.clone();
    let witness = Arc::new(());
    let weak = Arc::downgrade(&witness);
    faux.set_responses([FauxResponse::factory(move |call| async move {
        let _witness = witness;
        push(&logged, json!(call.model.id));
        Ok(reply("persisted"))
    })]);
    let saved = {
        let submitted = models
            .submit_deferred(
                faux.api_id(),
                request(route(faux.provider_id(), &b), "owner"),
            )
            .await
            .unwrap();
        serde_json::to_string(&submitted.deferred.unwrap()).unwrap()
    };
    let mut checks = vec![];
    let handle = serde_json::from_str::<DeferredHandle>(&saved).unwrap();
    checks.push(json!([
        "from-json",
        fetch(&models, &handle, Default::default()).await.row()
    ]));
    assert!(models.delete_provider(faux.provider_id()));
    checks.push(json!([
        "deleted",
        fetch(&models, &handle, Default::default()).await.row()
    ]));
    let other = provider(fixture, 1);
    other.register(&mut models).unwrap();
    checks.push(json!([
        "other-instance",
        fetch(&models, &handle, Default::default()).await.row()
    ]));
    faux.register(&mut models).unwrap();
    let handle = serde_json::from_str::<DeferredHandle>(&saved).unwrap();
    checks.push(json!([
        "original-instance",
        fetch(&models, &handle, Default::default()).await.row()
    ]));
    let settled_lifetime = weak.strong_count();
    let owner_stats = stats(&faux);

    let witness = Arc::new(());
    let weak = Arc::downgrade(&witness);
    faux.set_responses([FauxResponse::factory(move |_| async move {
        let _witness = witness;
        std::future::pending().await
    })]);
    let abandoned = models
        .submit_deferred(
            faux.api_id(),
            request(route(faux.provider_id(), &b), "drop owner"),
        )
        .await
        .unwrap();
    let data = abandoned.deferred.unwrap();
    let retained_while_registered = weak.strong_count();
    assert!(models.delete_provider(faux.provider_id()));
    let retained_while_owned = weak.strong_count();
    drop(faux);
    let released_with_handle = weak.strong_count();
    json!({"checks":checks,"calls":seen(&calls),"stats":owner_stats,"otherStats":stats(&other),
        "settledLifetime":settled_lifetime,"ownerLifetime":[retained_while_registered,retained_while_owned,released_with_handle],
        "handleDataSurvives":data.model_id == b})
}

struct LiveFactory(Arc<AtomicUsize>);
impl Drop for LiveFactory {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

async fn retained_factory(fixture: &Value) -> Value {
    let (models, faux) = setup(fixture, Some(0));
    let live = Arc::new(AtomicUsize::new(0));
    let entered = Arc::new(Notify::new());
    let (live_factory, notify) = (live.clone(), entered.clone());
    faux.set_responses([FauxResponse::factory(move |_| async move {
        live_factory.fetch_add(1, Ordering::SeqCst);
        let _probe = LiveFactory(live_factory);
        notify.notify_one();
        std::future::pending().await
    })]);
    let result = models
        .submit_deferred(
            faux.api_id(),
            request(route(faux.provider_id(), &faux.models()[1].id), "blocked"),
        )
        .await
        .unwrap();
    let handle = result.deferred.as_deref().unwrap();
    let token = CancellationToken::new();
    let mut stream = models.stream_deferred(
        handle,
        DeferredFetchCall {
            cancel: token.clone(),
            ..Default::default()
        },
    );
    entered.notified().await;
    token.cancel();
    let first = drain(&mut stream, None).await;
    assert!(stream.result_after_cleanup().await.is_err());
    let after_local = live.load(Ordering::SeqCst);
    models
        .cancel_deferred(handle, Default::default())
        .await
        .unwrap();
    let after_remote = live.load(Ordering::SeqCst);
    let after_cancel = fetch(&models, handle, Default::default()).await;
    let after_cleanup = live.load(Ordering::SeqCst);
    json!({"afterLocal":after_local,"afterRemote":after_remote,"afterCleanup":after_cleanup,
        "first":first.row(),"afterCancel":after_cancel.row(),"stats":stats(&faux)})
}

async fn agent_dispatch(fixture: &Value) -> Value {
    let (models, faux) = setup(fixture, Some(0));
    let models = Arc::new(models);
    let reads = Trace::default();
    faux.set_responses(faux.models().iter().map(|_| {
        let reads = reads.clone();
        FauxResponse::factory(move |call| async move {
            push(
                &reads,
                json!([
                    call.model.id,
                    history(call.request.context.messages()),
                    call.request.session_id
                ]),
            );
            Ok(reply(&format!("ready-{}", call.model.id)))
        })
    }));
    let mut submissions = vec![];
    let mut handles = vec![];
    for model in faux.models() {
        let mut agent =
            Agent::for_model(models.clone(), route(faux.provider_id(), &model.id)).unwrap();
        let mut options = AgentRequestOptions::default();
        options.deferred_api = Some(faux.api_id().clone());
        agent.set_request_options(options);
        agent.set_session_id(Some(format!("same-provider-{}", model.id)));
        let run = agent.prompt(format!("input-{}", model.id)).await;
        assert!(run.error().is_none(), "{:?}", run.error());
        handles.push(run.pending_deferred().unwrap().clone());
        submissions.push(
            agent
                .messages_snapshot()
                .iter()
                .map(|m| message(llm(m)))
                .collect::<Vec<_>>(),
        );
    }
    let before_fetch = json!([stats(&faux), seen(&reads).len()]);
    let mut delivered = vec![];
    for index in [1, 0] {
        let result = models
            .fetch_deferred(&handles[index], Default::default())
            .await
            .unwrap();
        delivered.push(assistant(&result));
    }
    json!({"submissions":submissions,"handles":handles.iter().map(handle).collect::<Vec<_>>(),
        "distinct":handles[0].id != handles[1].id,"beforeFetch":before_fetch,"delivered":delivered,
        "reads":seen(&reads),"stats":stats(&faux)})
}

// Hosts can explicitly send a ready fetch through Agent's public chat seam.
// This call consumes the handoff once. Subsequent requests use ordinary Faux.
struct FetchBridge {
    faux: FauxProvider,
    models: Arc<Models>,
    selected: ModelInfo,
    handle: Arc<Mutex<Option<DeferredHandle>>>,
}

impl ChatApi<()> for FetchBridge {
    fn api_id(&self) -> &ApiId {
        self.faux.api_id()
    }
    fn provider_id(&self) -> &str {
        self.faux.provider_id()
    }
    fn complete_record(&self) -> ModelInfo {
        self.selected.clone()
    }
    fn simple_options(&self) {}
    fn stream_prepared(&self, request: Request, (): (), auth: ResolvedAuth) -> EventStream {
        let handle = self.handle.lock().unwrap().take();
        match handle {
            Some(handle) => Box::pin(
                self.models
                    .stream_deferred(
                        &handle,
                        DeferredFetchCall {
                            cancel: request.cancel,
                            callbacks: request.callbacks,
                            ..Default::default()
                        },
                    )
                    .map(|event| event.map_err(|failure| failure.cause().clone())),
            ),
            None => self.faux.stream_prepared(request, (), auth),
        }
    }
}

struct Hooks(Trace);
impl AgentHooks for Hooks {
    fn finish_turn<'a>(
        &'a self,
        ctx: FinishTurnContext<'a>,
        _: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<TurnDecision, AgentError>> + Send + 'a>> {
        let Message::Assistant(msg) = llm(ctx.message) else {
            panic!("expected assistant at end of turn");
        };
        push(
            &self.0,
            json!([
                "finish",
                stop(msg.stop_reason),
                ctx.tool_results
                    .iter()
                    .map(|r| &r.tool_call_id)
                    .collect::<Vec<_>>()
            ]),
        );
        Box::pin(async { Ok(TurnDecision::Natural) })
    }
}

struct FixtureTool(ToolDef, Trace);
impl Tool for FixtureTool {
    fn definition(&self) -> ToolDef {
        self.0.clone()
    }
    fn execute(
        &self,
        id: &str,
        args: Value,
        _: CancellationToken,
        _: Option<opi_agent::tool::UpdateCallback>,
    ) -> Pin<Box<dyn Future<Output = Result<ToolResult, ToolError>> + Send>> {
        push(&self.1, json!(["execute", id, args]));
        Box::pin(async move {
            Ok(ToolResult {
                content: vec![OutputContent::Text {
                    text: format!("recorded:{}", args["count"]),
                }],
                details: None,
                is_error: false,
                terminate: false,
                truncated: false,
                diagnostics: vec![],
            })
        })
    }
}

struct Authorization(Trace);
impl ToolAuthorizer for Authorization {
    fn authorize(
        &self,
        request: ToolAuthorizationRequest,
        cancel: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<AuthorizationDecision, AuthorizationError>> + Send>>
    {
        push(&self.0, json!(["authorize", request.arguments]));
        common::PermissiveAuthorizer.authorize(request, cancel)
    }
}

fn snapshot(agent: &Agent, faux: &FauxProvider) -> Value {
    json!([
        agent
            .messages_snapshot()
            .iter()
            .map(|m| message(llm(m)))
            .collect::<Vec<_>>(),
        stats(faux)
    ])
}

async fn agent_trial(fixture: &Value, mode: &str) -> Value {
    let (mut agent_models, faux) = setup(fixture, None);
    let selected = faux.models()[usize::from(mode != "natural")].clone();
    let id = selected.id.clone();
    let is_tool = mode == "tool";
    let signals = Trace::default();
    let factories = Trace::default();
    let requests = Trace::default();
    let mut models = Models::new();
    faux.register(&mut models).unwrap();
    let models = Arc::new(models);
    let handoff = Arc::new(Mutex::new(None));
    if is_tool {
        agent_models
            .register_chat_api_route(
                Arc::new(FetchBridge {
                    faux: faux.clone(),
                    models: models.clone(),
                    selected,
                    handle: handoff.clone(),
                }),
                Arc::new(StaticAuthResolver::new(
                    AuthScheme::ApiKey,
                    "test-key".into(),
                )),
                AuthProvenanceSource::Static,
            )
            .unwrap();
    }
    let definition = ToolDef {
        name: string(&fixture["tool"]["name"]).into(),
        description: string(&fixture["tool"]["description"]).into(),
        input_schema: fixture["tool"]["parameters"].clone(),
        constrained_sampling: None,
    };
    let tools = if is_tool {
        common::registrations_from(vec![Box::new(FixtureTool(
            definition.clone(),
            signals.clone(),
        ))])
    } else {
        vec![]
    };
    let first_reply = if is_tool {
        let mut reply = faux_assistant_message([faux_tool_call(
            definition.name,
            fixture["toolCall"]["arguments"]
                .as_object()
                .unwrap()
                .clone(),
            Some(string(&fixture["toolCall"]["id"]).to_owned()),
        )]);
        reply.stop_reason = StopReason::ToolUse;
        reply
    } else {
        reply("resolved text")
    };
    let log = factories.clone();
    faux.set_responses([FauxResponse::factory(move |call| async move {
        push(
            &log,
            json!([
                "ready",
                call.model.id,
                history(call.request.context.messages()),
                call.request.session_id
            ]),
        );
        Ok(first_reply)
    })]);
    faux.append_responses(["next", "last"].map(|name| {
        let (requests, signals) = (requests.clone(), signals.clone());
        FauxResponse::factory(move |call| async move {
            push(
                &requests,
                json!([
                    name,
                    call.model.id,
                    history(call.request.context.messages())
                ]),
            );
            push(&signals, json!(["request", name]));
            Ok(reply(name))
        })
    }));
    let mut agent = Agent::new(
        Arc::new(agent_models),
        tools,
        Some(Arc::new(Authorization(signals.clone()))),
        route(faux.provider_id(), &id),
        None,
        InferenceConfig::default(),
        Default::default(),
        Box::new(Hooks(signals.clone())),
    )
    .unwrap();
    agent.set_session_id(Some("agent-fixture".into()));
    let mut opts = AgentRequestOptions::default();
    opts.deferred_api = Some(faux.api_id().clone());
    opts.callbacks = response(&signals, "response", &id);
    agent.set_request_options(opts.clone());
    let control = agent.control_handle();
    let _subscription = agent.subscribe(Box::new({
        let (trace, steering, follow) = (signals.clone(), string(&fixture["steering"]).to_owned(), string(&fixture["followUp"]).to_owned());
        move |event| {
            let row = match event {
                AgentEvent::MessageEnd { message: incoming } => {
                    if !is_tool && matches!(llm(incoming), Message::Assistant(msg) if msg.deferred.is_some()) {
                        control.steer(steering.clone());
                        control.follow_up(follow.clone());
                    }
                    json!(["message_end", message(llm(incoming))])
                }
                AgentEvent::ToolExecutionStart { tool_call_id, .. } => json!(["tool_execution_start", tool_call_id]),
                AgentEvent::ToolExecutionEnd { tool_call_id, .. } => json!(["tool_execution_end", tool_call_id]),
                AgentEvent::TurnStart => json!(["turn_start"]),
                AgentEvent::AgentStart => json!(["agent_start"]),
                AgentEvent::AgentEnd { .. } => json!(["agent_end"]),
                AgentEvent::TurnEnd { message, .. } => {
                    let Message::Assistant(msg) = llm(message) else { panic!("expected assistant"); };
                    json!(["turn_end", stop(msg.stop_reason)])
                }
                _ => return,
            };
            push(&trace, row);
        }
    }));
    let run = agent.prompt(string(&fixture["prompt"])).await;
    assert!(run.error().is_none(), "{:?}", run.error());
    let handle = run.pending_deferred().expect("pending handle").clone();
    let submitted = snapshot(&agent, &faux);
    if mode == "natural" {
        return json!({"submitted":submitted,"signals":seen(&signals),"factories":seen(&factories),"requests":seen(&requests)});
    }
    let polled = fetch(
        &models,
        &handle,
        DeferredFetchCall {
            wait_ms: 50,
            ..Default::default()
        },
    )
    .await;
    let ready = fetch(&models, &handle, Default::default()).await;
    let fetched = snapshot(&agent, &faux);
    opts.deferred_api = None;
    agent.set_request_options(opts);
    let mut state = agent.state_snapshot();
    state.context.pop();
    state
        .context
        .push(AgentMessage::Llm(Message::Assistant(ready.result.clone())));
    agent.replace_state(state.clone()).unwrap();
    let tail_rejected = if is_tool {
        let rejected = agent.continue_from_context().await;
        assert!(rejected.error().is_some());
        state.context.pop();
        agent.replace_state(state).unwrap();
        *handoff.lock().unwrap() = Some(handle);
        Some(true)
    } else {
        None
    };
    let installed = snapshot(&agent, &faux);
    let continued = agent.continue_from_context().await;
    assert!(continued.error().is_none(), "{:?}", continued.error());
    json!({"submitted":submitted,"polled":polled.row(),"ready":ready.row(),"fetched":fetched,
        "tailRejected":tail_rejected,"installed":installed,"resumed":snapshot(&agent,&faux),"signals":seen(&signals),
        "factories":seen(&factories),"requests":seen(&requests)})
}

async fn agent_cancellation(fixture: &Value) -> Vec<Value> {
    let mut results = vec![];
    for mode in ["response", "start"] {
        let (models, faux) = setup(fixture, Some(0));
        let models = Arc::new(models);
        let id = faux.models()[1].id.clone();
        let signals = Trace::default();
        let factories = Arc::new(AtomicUsize::new(0));
        let entered = factories.clone();
        faux.set_responses([FauxResponse::factory(move |_| async move {
            entered.fetch_add(1, Ordering::SeqCst);
            Ok(reply("after abort"))
        })]);
        let mut agent = Agent::new(
            models.clone(),
            vec![],
            None,
            route(faux.provider_id(), &id),
            None,
            InferenceConfig::default(),
            Default::default(),
            Box::new(Hooks(signals.clone())),
        )
        .unwrap();
        let control = agent.control_handle();
        let aborted = control.clone();
        let mut options = AgentRequestOptions::default();
        options.deferred_api = Some(faux.api_id().clone());
        options.callbacks = RequestCallbacks::new().with_on_response(Arc::new({
            let signals = signals.clone();
            move |status, headers| {
                push(&signals, json!(["response", status, headers.len(), id]));
                if mode == "response" {
                    aborted.abort();
                }
                Ok(())
            }
        }));
        agent.set_request_options(options);
        let _subscription = agent.subscribe(Box::new({
            let signals = signals.clone();
            move |event| {
                let step = match event {
                    AgentEvent::MessageStart { message: incoming }
                        if matches!(llm(incoming), Message::Assistant(_)) =>
                    {
                        if mode == "start" {
                            control.abort();
                        }
                        json!(["assistant_start"])
                    }
                    AgentEvent::MessageEnd { message: incoming } => {
                        let Message::Assistant(msg) = llm(incoming) else {
                            return;
                        };
                        json!([
                            "assistant_end",
                            stop(msg.stop_reason),
                            msg.deferred.is_some()
                        ])
                    }
                    AgentEvent::TurnEnd {
                        message: incoming, ..
                    } => {
                        let Message::Assistant(msg) = llm(incoming) else {
                            panic!("expected assistant");
                        };
                        json!(["turn_end", stop(msg.stop_reason)])
                    }
                    AgentEvent::AgentEnd { .. } => json!(["agent_end"]),
                    _ => return,
                };
                push(&signals, step);
            }
        }));
        let run = agent.prompt(string(&fixture["prompt"])).await;
        let state: Vec<_> = agent
            .messages_snapshot()
            .iter()
            .map(|entry| message(llm(entry)))
            .collect();
        let deferred = run.pending_deferred();
        let ready = if let Some(handle) = deferred {
            fetch(&models, handle, Default::default()).await.row()
        } else {
            Value::Null
        };
        results.push(
            json!({"mode":mode,"signals":seen(&signals),"state":state,"handle":deferred.map(handle),
            "ready":ready,"factories":factories.load(Ordering::SeqCst),"stats":stats(&faux),
            "error":run.error().is_some()}),
        );
    }
    results
}

async fn run(fixture: &Value) -> Value {
    json!({"dispatch":dispatch(fixture).await,"cancellation":cancellation(fixture).await,
        "owner":owner(fixture).await,"retainedFactory":retained_factory(fixture).await,
        "agentDispatch":agent_dispatch(fixture).await,"agentNatural":agent_trial(fixture,"natural").await,
        "agentText":agent_trial(fixture,"text").await,
        "agentTool":agent_trial(fixture,"tool").await,"agentCancellation":agent_cancellation(fixture).await})
}

fn main() {
    let path = std::env::args_os().nth(1).expect("fixture path");
    let fixture = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let observed = runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(15), run(&fixture))
            .await
            .expect("fixture timeout")
    });
    println!("{observed}");
}
