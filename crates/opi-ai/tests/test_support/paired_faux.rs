use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use opi_ai::callbacks::{CallbackError, RequestCallbacks};
use opi_ai::message::{
    AssistantContent, AssistantMessage, ImageSource, InputContent, MediaType, Message,
    OutputContent, ToolDef, ToolResultMessage, UserMessage,
};
use opi_ai::provider::operation::{DeferredCancelCall, DeferredFetchCall};
use opi_ai::provider::{
    CacheRetention, ProviderError, ProviderErrorSummary, Request, ThinkingConfig,
};
use opi_ai::stream::{AssistantStreamEvent, Pricing, StopReason};
use opi_ai::test_support::faux::{
    FauxModelDefinition, FauxOptions, FauxProvider, FauxResponse, faux_assistant_message,
    faux_text, faux_thinking, faux_tool_call,
};
use opi_ai::transcript::{Context, SystemMessage, SystemSection, ToolReference, normalize_context};
use opi_ai::types::deferred::DeferredHandle;
use opi_ai::{ApiId, ApiKind, ChatApi, ModelInfo, Models, SimpleOptions};
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

type Phases = Arc<Mutex<Vec<Value>>>;

fn string(field: &Value) -> &str {
    field.as_str().unwrap()
}

fn values(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

fn role(message: &Message) -> &'static str {
    match message {
        Message::System(_) => "system",
        Message::User(_) => "user",
        Message::Assistant(_) => "assistant",
        Message::ToolResult(_) => "toolResult",
        other => panic!("unexpected fixture role: {other:?}"),
    }
}

fn assistant_block(block: &Value) -> AssistantContent {
    match string(&block["type"]) {
        "text" => faux_text(string(&block["text"])),
        "thinking" => faux_thinking(string(&block["thinking"])),
        "toolCall" => faux_tool_call(
            string(&block["name"]),
            block["arguments"].as_object().unwrap().clone(),
            block["id"].as_str().map(str::to_owned),
        ),
        other => panic!("unexpected fixture content: {other}"),
    }
}

fn input_block(block: &Value) -> InputContent {
    match string(&block["type"]) {
        "text" => InputContent::Text {
            text: string(&block["text"]).into(),
        },
        "image" => {
            assert_eq!(block["mimeType"], "image/png");
            InputContent::Image {
                source: ImageSource::Base64 {
                    data: string(&block["data"]).into(),
                },
                media_type: MediaType::Png,
            }
        }
        other => panic!("unexpected input block: {other}"),
    }
}

fn messages(input: &Value) -> Vec<Message> {
    values(input)
        .map(|row| {
            let timestamp_ms = row["timestamp"].as_i64().unwrap();
            match string(&row["role"]) {
                "user" => Message::User(UserMessage {
                    content: if let Some(text) = row["content"].as_str() {
                        vec![InputContent::Text { text: text.into() }]
                    } else {
                        values(&row["content"]).map(input_block).collect()
                    },
                    timestamp_ms,
                }),
                "assistant" => Message::Assistant(faux_assistant_message(
                    values(&row["content"]).map(assistant_block),
                )),
                "system" => Message::System(SystemMessage {
                    content: string(&row["content"]).into(),
                    sections: row["sections"]
                        .as_object()
                        .into_iter()
                        .flatten()
                        .map(|(name, value)| SystemSection {
                            name: name.clone(),
                            value: value.as_str().map(str::to_owned),
                        })
                        .collect(),
                    tools_added: values(&row["toolsAdded"])
                        .map(|tool| ToolDef {
                            name: string(&tool["name"]).into(),
                            description: string(&tool["description"]).into(),
                            input_schema: tool["parameters"].clone(),
                            constrained_sampling: None,
                        })
                        .collect(),
                    tools_removed: values(&row["toolsRemoved"])
                        .map(|tool| ToolReference {
                            name: string(&tool["name"]).into(),
                        })
                        .collect(),
                    timestamp_ms,
                }),
                "toolResult" => Message::ToolResult(ToolResultMessage {
                    tool_call_id: string(&row["toolCallId"]).into(),
                    tool_name: string(&row["toolName"]).into(),
                    content: values(&row["content"])
                        .map(|block| match input_block(block) {
                            InputContent::Text { text } => OutputContent::Text { text },
                            InputContent::Image { source, media_type } => {
                                OutputContent::Image { source, media_type }
                            }
                            other => panic!("unexpected result block: {other:?}"),
                        })
                        .collect(),
                    details: None,
                    is_error: row["isError"].as_bool().unwrap(),
                    not_executed: None,
                    truncated: false,
                    timestamp_ms,
                }),
                other => panic!("unexpected fixture role: {other}"),
            }
        })
        .collect()
}

fn label_api(api: &str) -> &str {
    if api.starts_with("faux:") {
        "generated"
    } else {
        api
    }
}

fn handle_info(handle: &DeferredHandle) -> Value {
    json!([
        handle.provider,
        handle.model_id,
        label_api(&handle.api),
        handle.poll_after_ms,
        handle.id.starts_with("deferred:")
    ])
}

fn block_info(block: &AssistantContent) -> Value {
    match block {
        AssistantContent::Text { text, .. } => json!({"type":"text", "text":text}),
        AssistantContent::Thinking { thinking, .. } => {
            json!({"type":"thinking", "thinking":thinking})
        }
        AssistantContent::ToolCall { tool_call } => json!({
            "type":"toolCall", "id": tool_call.id, "name":tool_call.name,
            "arguments": serde_json::from_str::<Value>(&tool_call.arguments).unwrap(),
        }),
        other => panic!("unexpected reply block: {other:?}"),
    }
}

fn reply(message: &AssistantMessage) -> Value {
    let api = match &message.api {
        ApiKind::Custom(api) => label_api(api.as_str()).to_owned(),
        api => format!("{api:?}"),
    };
    let usage = &message.usage;
    let cost = &usage.cost;
    json!({
        "api": api, "provider": message.provider, "model": message.model,
        "stop": if message.stop_reason == StopReason::ToolUse { "toolUse" } else { message.stop_reason.as_str() },
        "error": message.error_message, "responseId": message.response_id,
        "timestamp": (message.timestamp_ms == 1234).then_some(message.timestamp_ms),
        "content": message.content.iter().map(block_info).collect::<Vec<_>>(),
        "handle": message.deferred.as_deref().map(handle_info),
        "usage": [usage.input_tokens, usage.output_tokens, usage.cache_read_tokens, usage.cache_write_tokens, usage.total_tokens],
        "cost": [cost.input_cost, cost.output_cost, cost.cache_read_cost, cost.cache_write_cost, cost.total],
    })
}

fn event_info(event: &AssistantStreamEvent) -> Value {
    use AssistantStreamEvent::*;
    match event {
        Start { partial } => json!(["start", null, null, reply(partial)]),
        Done { message, .. } => json!(["done", null, null, reply(message)]),
        TextStart {
            content_index,
            partial,
        } => json!(["text_start", content_index, null, reply(partial)]),
        TextDelta {
            content_index,
            delta,
            partial,
        } => json!(["text_delta", content_index, delta, reply(partial)]),
        TextEnd {
            content_index,
            content,
            partial,
        } => json!(["text_end", content_index, content, reply(partial)]),
        ThinkingStart {
            content_index,
            partial,
        } => json!(["thinking_start", content_index, null, reply(partial)]),
        ThinkingDelta {
            content_index,
            delta,
            partial,
        } => json!(["thinking_delta", content_index, delta, reply(partial)]),
        ThinkingEnd {
            content_index,
            content,
            partial,
        } => json!(["thinking_end", content_index, content, reply(partial)]),
        ToolCallStart {
            content_index,
            partial,
        } => json!(["toolcall_start", content_index, null, reply(partial)]),
        ToolCallDelta {
            content_index,
            delta,
            partial,
        } => json!(["toolcall_delta", content_index, delta, reply(partial)]),
        ToolCallEnd {
            content_index,
            tool_call,
            partial,
        } => json!([
            "toolcall_end",
            content_index,
            block_info(&AssistantContent::ToolCall {
                tool_call: tool_call.clone()
            }),
            reply(partial)
        ]),
        other => panic!("unexpected or legacy stream event {other:?}"),
    }
}

fn cache_name(retention: CacheRetention) -> Option<&'static str> {
    match retention {
        CacheRetention::None => None,
        CacheRetention::Disabled => Some("none"),
        CacheRetention::Short => Some("short"),
        CacheRetention::Long => Some("long"),
    }
}

fn step(spec: &Value, phases: &Phases) -> FauxResponse {
    if let Some(kind) = spec["factory"].as_str() {
        let reject = kind == "error";
        let phases = phases.clone();
        return FauxResponse::factory(move |call| async move {
            tokio::task::yield_now().await;
            phases.lock().unwrap().push(json!([
                "factory",
                call.model.id,
                call.model.capabilities.supports_thinking,
                call.request.session_id,
                cache_name(call.request.cache_retention),
                call.request.max_tokens,
                call.request.temperature,
                call.request
                    .thinking
                    .level
                    .wire_name()
                    .filter(|_| call.request.thinking.enabled),
                call.request
                    .context
                    .messages()
                    .iter()
                    .map(role)
                    .collect::<Vec<_>>(),
                call.state.call_count
            ]));
            if reject {
                return Err(ProviderError::StreamError(ProviderErrorSummary::sanitized(
                    "controlled factory error",
                )));
            }
            Ok(faux_assistant_message([faux_text(format!(
                "factory:{}",
                call.model.id
            ))]))
        });
    }
    let content = spec["text"].as_str().map_or_else(
        || values(&spec["content"]).map(assistant_block).collect(),
        |text| vec![faux_text(text)],
    );
    let mut message = faux_assistant_message(content);
    message.stop_reason = serde_json::from_value(match spec["stop"].as_str() {
        Some("toolUse") => json!("tool_use"),
        Some(reason) => json!(reason),
        None => json!("stop"),
    })
    .unwrap();
    message.error_message = spec["error"].as_str().map(str::to_owned);
    message.response_id = spec["responseId"].as_str().map(str::to_owned);
    if let Some(timestamp) = spec["timestamp"].as_i64() {
        message.timestamp_ms = timestamp;
    }
    message.into()
}

fn provider(group: &Value) -> FauxProvider {
    let models = values(&group["models"])
        .map(|record| {
            let mut model = FauxModelDefinition::new(string(&record["id"]));
            model.name = record["name"].as_str().map(str::to_owned);
            model.reasoning = record["reasoning"].as_bool().unwrap_or_default();
            model.supports_images = record["images"].as_bool().unwrap_or(true);
            model.context_window = record["contextWindow"]
                .as_u64()
                .unwrap_or(model.context_window);
            model.max_tokens = record["maxTokens"].as_u64().unwrap_or(model.max_tokens);
            model.input_limits =
                (!record["inputLimits"].is_null()).then(|| record["inputLimits"].clone());
            if let Some(rates) = record["cost"].as_array() {
                model.pricing = Pricing {
                    input_cost_per_mtok: rates[0].as_f64().unwrap(),
                    output_cost_per_mtok: rates[1].as_f64().unwrap(),
                    cache_read_cost_per_mtok: rates[2].as_f64().unwrap(),
                    cache_write_cost_per_mtok: rates[3].as_f64().unwrap(),
                };
            }
            model
        })
        .collect();
    let size = group["fixed"]
        .as_u64()
        .map(|size| usize::try_from(size).unwrap());
    FauxProvider::new(FauxOptions {
        api: group["api"].as_str().map(ApiId::new),
        provider: group["provider"].as_str().map(str::to_owned),
        models,
        token_size: (size, size),
        tokens_per_second: group["rate"].as_f64(),
        pending_fetches: group["pendingFetches"].as_u64().unwrap_or(0),
        poll_after_ms: group["pollAfterMs"].as_u64(),
    })
}

fn model_info(faux: &FauxProvider, model: &ModelInfo) -> Value {
    let pricing = model.pricing.as_ref().unwrap().base;
    let inputs = if model.capabilities.supports_images {
        vec!["text", "image"]
    } else {
        vec!["text"]
    };
    json!([
        model.id,
        model.display_name,
        label_api(faux.api_id().as_str()),
        faux.provider_id(),
        model.base_url,
        model.capabilities.supports_thinking,
        inputs,
        model.input_limits,
        model.capabilities.context_window,
        model.capabilities.max_output_tokens,
        [
            pricing.input_cost_per_mtok,
            pricing.output_cost_per_mtok,
            pricing.cache_read_cost_per_mtok,
            pricing.cache_write_cost_per_mtok
        ]
    ])
}

fn request(
    action: &Value,
    prompt: Vec<Message>,
    model: String,
    callbacks: RequestCallbacks,
    cancel: CancellationToken,
) -> Request {
    Request {
        model,
        context: normalize_context(Context {
            messages: prompt,
            ..Default::default()
        })
        .unwrap(),
        projection: Default::default(),
        max_tokens: action["maxTokens"].as_u64(),
        temperature: action["temperature"].as_f64(),
        sampling_params: None,
        thinking: action["reasoning"]
            .as_str()
            .map_or_else(ThinkingConfig::default, |level| ThinkingConfig {
                enabled: true,
                level: level.parse().unwrap(),
                budget_tokens: None,
            }),
        stop_sequences: Vec::new(),
        metadata: None,
        cancel,
        timeout: None,
        extra_headers: Vec::new(),
        cache_retention: match action["retention"].as_str() {
            Some("long") => CacheRetention::Long,
            Some("none") => CacheRetention::Disabled,
            Some(other) => panic!("unexpected cache retention: {other}"),
            None => CacheRetention::None,
        },
        session_id: action["session"].as_str().map(str::to_owned),
        callbacks,
        telemetry_context: None,
        transport: Default::default(),
    }
}

fn callbacks(phases: &Phases, reject: bool) -> RequestCallbacks {
    let response = phases.clone();
    let payload = phases.clone();
    RequestCallbacks::default()
        .with_async_on_response(move |status, headers| {
            let response = response.clone();
            async move {
                tokio::task::yield_now().await;
                response
                    .lock()
                    .unwrap()
                    .push(json!(["response", status, headers.len()]));
                if reject {
                    return Err(CallbackError::new("controlled observer error"));
                }
                Ok(())
            }
        })
        .with_on_payload(Arc::new(move |_| {
            payload.lock().unwrap().push(json!(["payload"]));
            Ok(None)
        }))
}

async fn observe_group(group: &Value, prompts: &Value) -> Value {
    let faux = provider(group);
    let record = faux.default_model();
    let mut models = Models::new();
    let absent = models
        .get_model(faux.provider_id(), record.model_id())
        .is_none();
    let registration = faux.register(&mut models).unwrap();
    let catalog: Vec<_> = models
        .get_models(Some(faux.provider_id()))
        .iter()
        .map(|model| model_info(&faux, model))
        .collect();
    let mut handles = HashMap::<&str, DeferredHandle>::new();
    let phases = Phases::default();
    let mut actions = Vec::new();
    for action in values(&group["actions"]) {
        if action["set"].is_array() {
            faux.set_responses(values(&action["set"]).map(|value| step(value, &phases)));
            continue;
        }
        if action["append"].is_array() {
            faux.append_responses(values(&action["append"]).map(|value| step(value, &phases)));
            continue;
        }
        let callbacks = callbacks(&phases, action["callbackError"] == true);
        let cancel = CancellationToken::new();
        if action["abort"] == "pre" {
            cancel.cancel();
        }
        let record = action["model"]
            .as_str()
            .map_or_else(|| record.clone(), |id| faux.get_model(id).unwrap());
        let stored = action["use"].as_str().map(|id| handles[id].clone());
        let handle = stored.clone().map(|mut handle| {
            if action["badId"] == true {
                handle.id = "missing".into();
            }
            handle
        });
        let op = action["op"].as_str();
        let mut events = Vec::new();
        let mut result = None;
        let mut same_handle = None;
        let mut cause = None;
        if op == Some("cancel") {
            models
                .cancel_deferred(
                    handle.as_ref().unwrap(),
                    DeferredCancelCall {
                        callbacks,
                        cancel,
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
        } else {
            let input = &prompts[action["prompt"].as_str().unwrap_or("basic")];
            let spec = format!("{}:{}", record.provider_id(), record.model_id());
            let mut outgoing = match op {
                Some("fetch") => models
                    .stream_deferred(
                        handle.as_ref().unwrap(),
                        DeferredFetchCall {
                            callbacks,
                            cancel: cancel.clone(),
                            wait_ms: action["waitMs"].as_u64().unwrap_or(0),
                            ..Default::default()
                        },
                    )
                    .start(),
                _ => {
                    let request = request(action, messages(input), spec, callbacks, cancel.clone());
                    if op == Some("submit") {
                        models
                            .stream_deferred_submit(faux.api_id(), request)
                            .start()
                    } else {
                        match action["mode"].as_str() {
                            Some("native") => models
                                .stream(record, request, registration.options(()))
                                .start(),
                            Some("direct") => models
                                .stream_direct(
                                    record,
                                    request,
                                    registration.options(()),
                                    opi_ai::test_support::resolved_auth(),
                                )
                                .start(),
                            _ => models
                                .stream_simple(
                                    record,
                                    request,
                                    SimpleOptions {
                                        temperature: action["temperature"].as_f64(),
                                        max_tokens: action["maxTokens"].as_u64(),
                                        ..Default::default()
                                    },
                                )
                                .start(),
                        }
                    }
                }
            };
            while let Some(outcome) = outgoing.next().await {
                let item = match outcome {
                    Ok(event) => event_info(&event),
                    Err(failure) => {
                        cause = Some(format!("{:?}", failure.cause().category()));
                        json!(["error", null, null, reply(failure.message())])
                    }
                };
                if item[0] == action["abort"] {
                    cancel.cancel();
                }
                events.push(item);
            }
            let message = outgoing
                .result_after_cleanup()
                .await
                .unwrap_or_else(|failure| failure.into_parts().0);
            if let Some(save) = action["save"].as_str() {
                handles.insert(save, message.deferred.as_deref().unwrap().clone());
            }
            same_handle = stored
                .as_ref()
                .zip(message.deferred.as_deref())
                .map(|(before, after)| before == after);
            result = Some(reply(&message));
        }
        let state = faux.state();
        actions.push(json!({
            "id":action["id"], "phases":std::mem::take(&mut *phases.lock().unwrap()), "events":events, "result":result, "cause":cause,
            "remaining":faux.pending_response_count(), "sameHandle":same_handle,
            "state":[state.call_count, state.deferred_fetch_count,
                state.cancelled_deferred.iter().map(handle_info).collect::<Vec<_>>()],
        }));
    }
    assert!(models.delete_provider(faux.provider_id()));
    let gone = models
        .get_model(faux.provider_id(), record.model_id())
        .is_none();
    json!({"id":group["id"], "absent":absent, "catalog":catalog, "gone":gone, "actions":actions})
}

#[tokio::test]
#[ignore = "run via replay_faux.py with its frozen scenario file"]
async fn observe_pi_1_6_1_faux() {
    let fixture = std::env::var_os("OPI_FAUX_SCENARIOS").unwrap();
    let fixture: Value = serde_json::from_slice(&std::fs::read(fixture).unwrap()).unwrap();
    let mut groups = Vec::new();
    for group in values(&fixture["groups"]) {
        groups.push(observe_group(group, &fixture["prompts"]).await);
    }
    let a = FauxProvider::default();
    let b = FauxProvider::default();
    let tools = [
        faux_tool_call("a", Default::default(), None),
        faux_tool_call("a", Default::default(), None),
    ];
    let tools = tools.iter().map(block_info).collect::<Vec<_>>();
    let api_generated = a.api_id() != b.api_id()
        && [a, b]
            .iter()
            .all(|faux| label_api(faux.api_id().as_str()) == "generated");
    let tool_generated = tools[0]["id"] != tools[1]["id"]
        && tools
            .iter()
            .all(|tool| string(&tool["id"]).starts_with("tool:"));
    println!(
        "OPI_FAUX_TRACE={}",
        json!({
            "public":{"apiGenerated":api_generated, "toolGenerated":tool_generated}, "groups":groups,
        })
    );
}

fn basic_request(cancel: CancellationToken) -> Request {
    request(
        &Value::Null,
        vec![],
        "faux:faux-1".into(),
        RequestCallbacks::default(),
        cancel,
    )
}

#[tokio::test]
async fn faux_unpaced_cancellation_during_chunk_yield_keeps_observed_prefix() {
    let faux = FauxProvider::new(FauxOptions {
        token_size: (Some(1), Some(1)),
        ..Default::default()
    });
    for cancel_before_yield in [false, true] {
        faux.set_responses([faux_assistant_message([faux_text("abcdefgh")]).into()]);
        let cancel = CancellationToken::new();
        let mut stream = faux.stream_prepared(
            basic_request(cancel.clone()),
            (),
            opi_ai::test_support::resolved_auth(),
        );
        assert!(matches!(
            stream.next().await,
            Some(Ok(AssistantStreamEvent::Start { .. }))
        ));
        assert!(matches!(
            stream.next().await,
            Some(Ok(AssistantStreamEvent::TextStart { .. }))
        ));
        assert!(futures_util::poll!(stream.next()).is_pending());
        assert!(
            matches!(stream.next().await, Some(Ok(AssistantStreamEvent::TextDelta { delta, .. })) if delta == "abcd")
        );
        if cancel_before_yield {
            cancel.cancel();
        }
        assert!(futures_util::poll!(stream.next()).is_pending());
        if !cancel_before_yield {
            cancel.cancel();
        }
        let Some(Err(ProviderError::StreamFailure(failure))) = stream.next().await else {
            panic!("expected cancellation on the scheduled delta");
        };
        assert!(matches!(failure.cause(), ProviderError::Cancelled));
        assert_eq!(failure.message().content, [faux_text("abcd")]);
        assert!(stream.next().await.is_none());
    }
}

#[tokio::test]
async fn faux_replaces_only_the_selected_collection() {
    let first = FauxProvider::default();
    first.set_responses([faux_assistant_message([faux_text("first")]).into()]);
    let second = FauxProvider::default();
    second.set_responses([faux_assistant_message([faux_text("second")]).into()]);
    let mut collections = [Models::new(), Models::new()];
    let old = first.register(&mut collections[0]).unwrap();
    first.register(&mut collections[1]).unwrap();
    second.register(&mut collections[0]).unwrap();

    let missing = collections[0]
        .complete(
            first.default_model(),
            basic_request(Default::default()),
            old.options(()),
        )
        .await
        .unwrap_err();
    assert!(matches!(missing.cause(), ProviderError::Config(_)));
    assert_eq!(first.pending_response_count(), 1);
    let prepared = collections[0]
        .prepare_call("faux:faux-1", basic_request(Default::default()))
        .await
        .unwrap();
    let one = prepared
        .start_attempt_with_telemetry()
        .unwrap()
        .result()
        .await
        .unwrap();
    let two = collections[1]
        .complete_simple(
            first.default_model(),
            basic_request(Default::default()),
            SimpleOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(one.content, vec![faux_text("second")]);
    assert_eq!(two.content, vec![faux_text("first")]);
    assert_eq!(
        (first.state().call_count, second.state().call_count),
        (1, 1)
    );
}

#[tokio::test]
async fn faux_registration_keeps_the_existing_deferred_owner() {
    let mut models = Models::new();
    let owner = FauxProvider::new(FauxOptions {
        api: Some(ApiId::new("shared-faux")),
        ..Default::default()
    });
    owner.register(&mut models).unwrap();
    owner.set_responses([faux_assistant_message([faux_text("owner")]).into()]);
    let pending = models
        .submit_deferred(owner.api_id(), basic_request(Default::default()))
        .await
        .unwrap();

    let prior = FauxProvider::new(FauxOptions {
        provider: Some("other".into()),
        models: vec![FauxModelDefinition::new("old-model")],
        ..Default::default()
    });
    prior.register(&mut models).unwrap();
    let colliding = FauxProvider::new(FauxOptions {
        api: Some(owner.api_id().clone()),
        provider: Some("other".into()),
        ..Default::default()
    });
    assert!(matches!(
        colliding.register(&mut models),
        Err(opi_ai::registry::RegistrationError::DeferredApiInUse { api, provider })
            if api == "shared-faux" && provider == "faux"
    ));
    assert!(models.get_model("other", "old-model").is_some());
    assert!(models.get_model("other", "faux-1").is_none());
    let reply = models
        .fetch_deferred(
            pending.deferred.as_deref().unwrap(),
            DeferredFetchCall::default(),
        )
        .await
        .unwrap();
    assert_eq!(reply.content, vec![faux_text("owner")]);
}

struct DropProbe(Arc<AtomicUsize>);

impl Drop for DropProbe {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn faux_cancel_drops_an_ordinary_factory_before_cleanup_returns() {
    let faux = FauxProvider::default();
    let mut models = Models::new();
    let handle = faux.register(&mut models).unwrap();
    let entered = Arc::new(Notify::new());
    let dropped = Arc::new(AtomicUsize::new(0));
    let probe = DropProbe(dropped.clone());
    let notify = entered.clone();
    faux.set_responses([FauxResponse::factory(move |_| async move {
        let _probe = probe;
        notify.notify_one();
        std::future::pending().await
    })]);

    let cancel = CancellationToken::new();
    let call = models.stream(
        faux.default_model(),
        basic_request(cancel.clone()),
        handle.options(()),
    );
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .unwrap();
    cancel.cancel();
    let failure = tokio::time::timeout(Duration::from_secs(5), call.result_after_cleanup())
        .await
        .unwrap()
        .unwrap_err();
    assert!(matches!(failure.cause(), ProviderError::Cancelled));
    assert_eq!(dropped.load(Ordering::SeqCst), 1);
    assert_eq!(faux.pending_response_count(), 0);
}

#[tokio::test]
async fn faux_deferred_uses_requested_model_and_rejects_a_sibling_jobs_handle() {
    let faux = FauxProvider::new(FauxOptions {
        models: vec![
            FauxModelDefinition::new("first"),
            FauxModelDefinition::new("second"),
        ],
        pending_fetches: 1,
        ..Default::default()
    });
    let mut models = Models::new();
    faux.register(&mut models).unwrap();
    faux.set_responses([FauxResponse::factory(|call| async move {
        assert_eq!(call.model.id, "second");
        Ok(faux_assistant_message([faux_text("picked second")]))
    })]);
    let mut request = basic_request(Default::default());
    request.model = format!("{}:second", faux.provider_id());
    let handle = *models
        .submit_deferred(faux.api_id(), request)
        .await
        .unwrap()
        .deferred
        .unwrap();
    assert_eq!(handle.model_id, "second");

    let forged = DeferredHandle {
        model_id: "first".into(),
        ..handle.clone()
    };
    assert!(models.validate_deferred_handle(&forged, None).is_ok());
    assert!(
        models
            .cancel_deferred(&forged, DeferredCancelCall::default())
            .await
            .is_err()
    );
    assert!(faux.state().cancelled_deferred.is_empty());

    let pending = models
        .fetch_deferred(&handle, DeferredFetchCall::default())
        .await
        .unwrap();
    assert_eq!(pending.deferred.as_deref(), Some(&handle));
    let ready = models
        .fetch_deferred(&handle, DeferredFetchCall::default())
        .await
        .unwrap();
    assert_eq!(ready.model, "second");
    assert_eq!(ready.content, vec![faux_text("picked second")]);
}

#[tokio::test]
async fn faux_concurrent_ready_fetches_share_the_factory_after_local_abort() {
    let faux = FauxProvider::default();
    let mut models = Models::new();
    faux.register(&mut models).unwrap();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let (entered_factory, release_factory, counted) =
        (entered.clone(), release.clone(), calls.clone());
    faux.set_responses([FauxResponse::factory(move |_| async move {
        counted.fetch_add(1, Ordering::SeqCst);
        entered_factory.notify_one();
        release_factory.notified().await;
        Ok(faux_assistant_message([faux_text("ready")]))
    })]);
    let handle = *models
        .submit_deferred(faux.api_id(), basic_request(Default::default()))
        .await
        .unwrap()
        .deferred
        .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let cancel = CancellationToken::new();
    let first = models.stream_deferred(
        &handle,
        DeferredFetchCall {
            cancel: cancel.clone(),
            ..Default::default()
        },
    );
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .unwrap();
    let later = models.stream_deferred(&handle, DeferredFetchCall::default());
    cancel.cancel();
    let failure = tokio::time::timeout(Duration::from_secs(5), first.result_after_cleanup())
        .await
        .unwrap()
        .unwrap_err();
    assert!(matches!(failure.cause(), ProviderError::Cancelled));
    let third = models.stream_deferred(&handle, DeferredFetchCall::default());
    release.notify_one();
    let ready = tokio::time::timeout(Duration::from_secs(5), later.result_after_cleanup())
        .await
        .unwrap()
        .unwrap();
    let replayed = tokio::time::timeout(Duration::from_secs(5), third.result_after_cleanup())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ready.content, vec![faux_text("ready")]);
    assert_eq!(replayed, ready);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(faux.state().deferred_fetch_count, 3);
}

#[derive(Debug)]
struct DeferredContextWitness(opi_telemetry::TelemetryContext);

impl opi_telemetry::backend::ContextBackend for DeferredContextWitness {
    fn start_span(
        &self,
        options: &opi_telemetry::SpanOptions,
    ) -> opi_telemetry::Result<Arc<dyn opi_telemetry::backend::SpanBackend>> {
        self.0.backend().start_span(options)
    }

    fn metrics(&self) -> Arc<dyn opi_telemetry::backend::MetricsBackend> {
        self.0.backend().metrics()
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[tokio::test]
async fn faux_deferred_value_releases_the_submission_context_before_fetch() {
    for retention in [CacheRetention::Disabled, CacheRetention::None] {
        let faux = FauxProvider::default();
        let mut models = Models::new();
        faux.register(&mut models).unwrap();
        faux.set_responses([faux_assistant_message([faux_text("ready")]).into()]);
        let proof = Arc::new(DeferredContextWitness(
            opi_telemetry::TelemetryContext::noop(),
        ));
        let weak = Arc::downgrade(&proof);
        let mut request = basic_request(Default::default());
        request.context = normalize_context(Context {
            messages: vec![Message::User(UserMessage {
                content: vec![InputContent::Text {
                    text: "deferred usage probe".into(),
                }],
                timestamp_ms: 0,
            })],
            ..Default::default()
        })
        .unwrap();
        request.telemetry_context = Some(opi_telemetry::TelemetryContext::new(proof));
        request.session_id = Some("reuse-deferred".into());
        request.cache_retention = retention;
        let handle = *models
            .submit_deferred(faux.api_id(), request)
            .await
            .unwrap()
            .deferred
            .unwrap();
        assert_eq!(
            weak.strong_count(),
            0,
            "a pending value job needs usage and a result, not request telemetry"
        );
        let first = models
            .fetch_deferred(&handle, Default::default())
            .await
            .unwrap();
        let second = models
            .fetch_deferred(&handle, Default::default())
            .await
            .unwrap();
        assert_eq!(first, second);
        assert_eq!(first.content, vec![faux_text("ready")]);
        assert_eq!(first.usage.cache_read_tokens, 0);
        assert_eq!(
            first.usage.cache_write_tokens > 0,
            retention != CacheRetention::Disabled
        );
    }
}

#[tokio::test]
async fn faux_deferred_remote_cancel_releases_ready_waiters_and_request() {
    let faux = FauxProvider::default();
    let mut models = Models::new();
    faux.register(&mut models).unwrap();
    let proof = Arc::new(DeferredContextWitness(
        opi_telemetry::TelemetryContext::noop(),
    ));
    let weak = Arc::downgrade(&proof);
    let mut request = basic_request(Default::default());
    request.telemetry_context = Some(opi_telemetry::TelemetryContext::new(proof));
    let entered = Arc::new(Notify::new());
    let factory = entered.clone();
    faux.set_responses([FauxResponse::factory(move |call| async move {
        assert!(call.request.telemetry_context.is_some());
        factory.notify_one();
        std::future::pending().await
    })]);
    let handle = *models
        .submit_deferred(faux.api_id(), request)
        .await
        .unwrap()
        .deferred
        .unwrap();
    assert_eq!(
        weak.strong_count(),
        1,
        "a scheduled factory still owns its prepared input"
    );
    let first = models.stream_deferred(&handle, Default::default());
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .unwrap();
    let second_entered = Arc::new(Notify::new());
    let second_response = second_entered.clone();
    let second = models.stream_deferred(
        &handle,
        DeferredFetchCall {
            callbacks: RequestCallbacks::new().with_on_response(Arc::new(move |_, _| {
                second_response.notify_one();
                Ok(())
            })),
            ..Default::default()
        },
    );
    tokio::time::timeout(Duration::from_secs(5), second_entered.notified())
        .await
        .unwrap();
    models
        .cancel_deferred(&handle, DeferredCancelCall::default())
        .await
        .unwrap();
    let (first, second) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(first.result_after_cleanup(), second.result_after_cleanup())
    })
    .await
    .unwrap();
    for outcome in [first, second] {
        assert!(matches!(
            outcome.unwrap_err().cause(),
            ProviderError::Config(_)
        ));
    }
    assert_eq!(weak.strong_count(), 0);
    assert!(
        models
            .fetch_deferred(&handle, Default::default())
            .await
            .is_err()
    );
}
