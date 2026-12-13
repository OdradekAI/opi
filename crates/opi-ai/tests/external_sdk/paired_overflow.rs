//! Paired overflow observations through the external SDK and a controlled peer.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{Stream, StreamExt};
use opi_ai::auth::{AuthScheme, StaticAuthResolver};
use opi_ai::catalog::CatalogModel;
use opi_ai::http::HttpClient;
use opi_ai::message::{
    AssistantMessage, get_overflow_patterns, is_context_overflow, is_recoverable_length,
};
use opi_ai::provider::CacheRetention;
use opi_ai::providers::{
    anthropic::AnthropicProvider, bedrock::BedrockProvider, gemini::google_provider,
    mistral::MistralConversationsProvider, openai::OpenAiChatProvider,
    openai_responses::OpenAiResponsesProvider,
};
use opi_ai::retry::{
    AcquisitionPolicy, WholeCallRetryClassification, classify_whole_call_retry,
    smithy::SmithyRetryConfig,
};
use opi_ai::stream::{AssistantStreamEvent, StopReason, Usage};
use opi_ai::{
    ApiKind, AuthProvenanceSource, CallFailure, ChatModelRecord, ChatStream, ModelInfo, Models,
    Provider, RequestCallbacks, SimpleOptions,
};
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use super::fixtures::{message_text, user_request};

fn string(value: &Value) -> &str {
    value.as_str().expect("fixture string")
}

fn assistant(
    provider: &str,
    stop_reason: StopReason,
    error: Option<&str>,
    usage: Usage,
) -> AssistantMessage {
    AssistantMessage {
        projection: None,
        content: vec![],
        api: ApiKind::OpenAi,
        provider: provider.to_owned(),
        model: "fixture".to_owned(),
        response_model: None,
        wire: None,
        response_id: None,
        usage,
        stop_reason,
        error_message: error.map(str::to_owned),
        timestamp_ms: 0,
        diagnostics: vec![],
        duration_ms: None,
        raw_stop_reason: None,
        provider_thinking_level: None,
        deferred: None,
    }
}

pub(super) fn decide(message: &AssistantMessage, window: Option<u64>, desired: u64) -> Value {
    json!({
        "overflow": is_context_overflow(message, window),
        "withoutWindow": is_context_overflow(message, None),
        "recoverable": is_recoverable_length(message, desired),
    })
}

fn public_cases(fixture: &Value) -> Value {
    let _: fn(&AssistantMessage, Option<u64>) -> bool = is_context_overflow;
    let _: fn(&AssistantMessage, u64) -> bool = is_recoverable_length;
    let patterns: fn() -> &'static [regex::Regex] = get_overflow_patterns;
    let patterns = patterns();
    let diagnostics: Map<_, _> = fixture["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            let message = assistant(
                string(&row[1]),
                StopReason::Error,
                row[2].as_str(),
                Usage::unknown(),
            );
            let mut result = decide(&message, Some(10000), 64);
            let hits: Vec<_> = patterns
                .iter()
                .enumerate()
                .filter_map(|(index, pattern)| {
                    message
                        .error_message
                        .as_deref()
                        .is_some_and(|text| pattern.is_match(text))
                        .then_some(index + 1)
                })
                .collect();
            result["hits"] = json!(hits);
            (string(&row[0]).to_owned(), result)
        })
        .collect();

    let usage: Map<_, _> = fixture["usage"]
        .as_array()
        .unwrap()
        .iter()
        .map(|test| {
            let count = |field: &str| test[field].as_u64().unwrap_or_default().try_into().unwrap();
            let usage = if test["known"] == false {
                Usage::unknown()
            } else {
                Usage::reported(
                    count("input"),
                    count("output"),
                    count("cacheRead"),
                    count("cacheWrite"),
                    None,
                    None,
                )
                .with_total_tokens(test["total"].as_u64())
            };
            let reason = string(&test["stop"]).replace("toolUse", "tool_use");
            let reason = serde_json::from_value(json!(reason)).unwrap();
            let message = assistant("fixture", reason, test["message"].as_str(), usage);
            let window = match test.get("window") {
                Some(value) => value.as_u64(),
                None => Some(10000),
            };
            (
                string(&test["id"]).to_owned(),
                decide(&message, window, test["desired"].as_u64().unwrap_or(64)),
            )
        })
        .collect();
    json!({"diagnostics":diagnostics, "usage":usage, "patterns":{
        "expressions":patterns.iter().map(regex::Regex::as_str).collect::<Vec<_>>(),
        "sameSlice":std::ptr::eq(patterns, get_overflow_patterns()),
    }})
}

#[derive(Default)]
struct Trace {
    steps: Vec<String>,
    payload: Vec<Value>,
}

async fn observe_events(
    call: &mut (impl Stream<Item = Result<AssistantStreamEvent, CallFailure>> + Unpin),
    trace: &Mutex<Trace>,
    cancel_delta: bool,
    cancel: &CancellationToken,
    record_attempt_errors: bool,
) -> Vec<String> {
    let mut events = Vec::new();
    while let Some(item) = call.next().await {
        let kind = match item {
            Ok(event) => string(&serde_json::to_value(event).unwrap()["type"]).to_owned(),
            Err(_) => "error".to_owned(),
        };
        if kind != "error" || record_attempt_errors {
            trace.lock().unwrap().steps.push(format!("event:{kind}"));
        }
        if cancel_delta && kind == "text_delta" {
            cancel.cancel();
        }
        events.push(kind);
    }
    events
}

pub(super) fn model_and_registry(
    test: &Value,
    routes: &Value,
    peer: &str,
    client: &Arc<HttpClient>,
) -> (ModelInfo, Models) {
    let id = string(&test["id"]);
    let route = string(&test["route"]);
    let provider = string(&test["provider"]);
    let model_id = string(&routes[route]["model"]);
    let base = format!("{peer}/{id}{}", string(&routes[route]["base"]));
    let mut record = json!({
        "type":"chat", "provider":provider, "api":routes[route]["api"], "id":model_id, "name":model_id,
        "baseUrl":base, "contextWindow":test["window"].as_u64().unwrap_or(10000),
        "maxTokens":test["modelMax"].as_u64().unwrap_or(64),
        "input":test.get("input").cloned().unwrap_or_else(|| json!(["text"])), "reasoning":false,
        "cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0}
    });
    if route == "chat" {
        record["compat"] = json!({"supportsStore":false, "maxTokensField":"max_tokens",
            "supportsDeveloperRole":false, "supportsUsageInStreaming":true});
    }
    let model = CatalogModel::parse(provider, &record)
        .unwrap()
        .to_chat_model_info()
        .unwrap();
    let selected = model.clone();
    let adapter: Box<dyn Provider> = match route {
        "chat" => Box::new(OpenAiChatProvider::for_route(
            Some(base),
            provider.into(),
            Default::default(),
            vec![model],
            client.clone(),
        )),
        "responses" => Box::new(OpenAiResponsesProvider::for_route(
            Some(base),
            provider.into(),
            Default::default(),
            vec![model],
            client.clone(),
        )),
        "anthropic" => Box::new(AnthropicProvider::for_route(
            provider.into(),
            vec![model],
            Some(base),
            Default::default(),
            client.clone(),
            false,
        )),
        "google" => Box::new(google_provider(None, client.clone()).with_models(vec![model])),
        "mistral" => {
            Box::new(MistralConversationsProvider::new(Some(base)).with_models(vec![model]))
        }
        "bedrock" => Box::new(
            BedrockProvider::new(Some(base), client.clone())
                .with_models(vec![model])
                .with_retry_config(SmithyRetryConfig {
                    max_attempts: 1,
                    ..Default::default()
                }),
        ),
        _ => panic!("unknown route {route}"),
    };
    let scheme = if matches!(route, "anthropic" | "google") {
        AuthScheme::ApiKey
    } else {
        AuthScheme::Bearer
    };
    let mut models = Models::new();
    models
        .register_route(
            adapter,
            Arc::new(StaticAuthResolver::new(
                scheme,
                "synthetic-overflow".to_owned().into(),
            )),
            AuthProvenanceSource::Static,
            Default::default(),
        )
        .unwrap();
    (selected, models)
}

async fn observe(test: &Value, routes: &Value, peer: &str, client: &Arc<HttpClient>) -> Value {
    let id = string(&test["id"]);
    let provider = string(&test["provider"]);
    let (model, models) = model_and_registry(test, routes, peer, client);
    let model_id = &model.id;
    let spec = format!("{provider}:{model_id}");
    let selected = ChatModelRecord::new(provider, model);
    let mut request = user_request(&spec, "Continue");
    request.max_tokens = Some(64);
    request.cache_retention = CacheRetention::Disabled;
    request.timeout = Some(Duration::from_secs(5));
    let trace = Arc::new(Mutex::new(Trace::default()));
    let cancel = request.cancel.clone();
    let cancel_response = test["cancel"] == "response";
    request.callbacks = RequestCallbacks::new()
        .with_on_payload(Arc::new({
            let trace = trace.clone();
            move |body| {
                let mut trace = trace.lock().unwrap();
                trace.steps.push("payload".into());
                trace.payload.push(body.clone());
                Ok(None)
            }
        }))
        .with_on_response(Arc::new({
            let trace = trace.clone();
            let cancel = cancel.clone();
            move |status, _| {
                trace
                    .lock()
                    .unwrap()
                    .steps
                    .push(format!("response:{status}"));
                if cancel_response {
                    cancel.cancel();
                }
                Ok(())
            }
        }));
    if test["cancel"] == "before" {
        cancel.cancel();
    }
    let mut attempts = Vec::new();
    let mut prepared_route = None;
    let (events, outcome) = if let Some(retries) = test["retries"].as_u64() {
        let prepared = models
            .prepare_call_with_policy(
                &spec,
                request,
                AcquisitionPolicy::with_max_retries(retries.try_into().unwrap()),
            )
            .await
            .unwrap();
        prepared_route = Some(json!([
            prepared.route().provider_id,
            prepared.route().model_id
        ]));
        loop {
            let mut stream = ChatStream::new(prepared.start_attempt().unwrap());
            let events = observe_events(&mut stream, &trace, false, &cancel, false).await;
            let result = stream.result().await;
            attempts.push(events.clone());
            if let Some(admission) = prepared.retry_admission() {
                tokio::time::sleep(Duration::from_millis(admission.delay_ms.max(1))).await;
            } else {
                trace.lock().unwrap().steps.push("event:error".into());
                break (events, result);
            }
        }
    } else {
        let mut call = models.stream_simple(
            selected,
            request,
            SimpleOptions {
                max_tokens: Some(64),
                ..Default::default()
            },
        );
        let events =
            observe_events(&mut call, &trace, test["cancel"] == "delta", &cancel, true).await;
        (events, call.result_after_cleanup().await)
    };
    let (message, cause, category) = match outcome {
        Ok(message) => (message, None, None),
        Err(failure) => {
            let (message, cause) = failure.into_parts();
            (
                message,
                Some(cause.to_string()),
                Some(format!("{:?}", cause.category())),
            )
        }
    };
    let trace = trace.lock().unwrap();
    let use_ = &message.usage;
    let detail = decide(&message, Some(10000), 64);
    json!({
        "id": id, "trace": trace.steps, "payload": trace.payload, "events": events, "attempts":attempts,
        "preparedRoute":prepared_route,
        "stop": message.stop_reason.as_str(), "rawStop":message.raw_stop_reason, "responseId":message.response_id,
        "text": message_text(&message), "provider":message.provider, "model":message.model,
        "usage":[use_.input_tokens,use_.output_tokens,use_.cache_read_tokens,use_.cache_write_tokens],
        "reported":use_.is_reported(), "errorMessage":message.error_message, "cause":cause, "category":category,
        "overflow":detail["overflow"], "withoutWindow":detail["withoutWindow"], "recoverable":detail["recoverable"],
        "retryable":matches!(classify_whole_call_retry(&message), WholeCallRetryClassification::Transient),
    })
}

pub(super) async fn observe_fixture(fixture: &Value, peer: &str) -> Value {
    let client = Arc::new(HttpClient::new());
    let mut rows = Vec::new();
    for test in fixture["wire"].as_array().unwrap() {
        rows.push(observe(test, &fixture["routes"], peer, &client).await);
    }
    json!({"public":public_cases(fixture), "rows":rows})
}

#[tokio::test]
#[ignore = "requires the pinned Pi overflow comparison and a loopback peer"]
async fn observe_pi_1_6_1_overflow() {
    let path = std::env::var_os("OPI_OVERFLOW_FIXTURE").unwrap();
    let fixture: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let peer = std::env::var("OPI_OVERFLOW_PEER").unwrap();
    let origin = url::Url::parse(&peer).unwrap();
    assert_eq!(origin.host_str(), Some("127.0.0.1"));
    assert_eq!(origin.scheme(), "http");
    assert_eq!(origin.origin().ascii_serialization(), peer);
    println!("OVERFLOW {}", observe_fixture(&fixture, &peer).await);
}
