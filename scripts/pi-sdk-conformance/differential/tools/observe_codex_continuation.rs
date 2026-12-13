//! A standalone consumer linked to the ordinary Cargo release libraries.

use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{Stream, StreamExt};
use opi_ai::api::openai_codex_responses::{CodexChatApi, CodexOptions, CodexReasoningEffort};
use opi_ai::http::{HttpClient, HttpClientBuilder, RedirectPolicy, proxy_from_env};
use opi_ai::message::{
    AssistantContent, AssistantMessage, InputContent, Message, OutputContent, ToolDef,
    ToolResultMessage, UserMessage,
};
use opi_ai::provider::{
    CacheRetention, ProviderError, Request, ThinkingConfig, TransportPreference,
};
use opi_ai::providers::openai::OpenAiChatProvider;
use opi_ai::providers::openai_codex::OpenAiCodexResponsesProvider;
use opi_ai::tls::TlsOptions;
use opi_ai::transcript::{Context, normalize_context};
use opi_ai::{
    AssistantStreamEvent, AuthProvenanceSource, AuthResolver, AuthScheme, BoxAuthFuture,
    CallFailure, ChatApiHandle, ChatModelRecord, ModelCapabilities, ModelInfo, Models,
    RequestCallbacks, ResolvedAuth, SimpleOptions, StaticAuthResolver, ThinkingLevel, WireApi,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

const PROVIDER: &str = "openai-codex";

#[derive(Clone, Deserialize)]
struct Credential {
    secret: String,
    account: Option<String>,
}

#[derive(Default)]
struct Bearer(Mutex<Option<Credential>>);

impl AuthResolver for Bearer {
    fn resolve(&self) -> BoxAuthFuture<'_, Result<ResolvedAuth, ProviderError>> {
        Box::pin(async {
            let credential = self.0.lock().unwrap().clone().expect("fixture credential");
            Ok(ResolvedAuth {
                env: Default::default(),
                scheme: AuthScheme::Bearer,
                secret: credential.secret.into(),
                base_url: None,
                account_id: credential.account,
                provenance: Default::default(),
            })
        })
    }
}

#[derive(Deserialize)]
struct Step {
    step: String,
    op: Option<String>,
    session: Option<String>,
    transport: Option<String>,
    model: Option<String>,
    protocol: Option<String>,
    #[serde(default)]
    history: Vec<Value>,
    system: Option<String>,
    retries: Option<u32>,
    retry_cap: Option<u64>,
    cancel: Option<String>,
    connect_ms: Option<u64>,
    credential: Credential,
    #[serde(default)]
    headers: HashMap<String, String>,
    transform_headers: Option<HashMap<String, String>>,
    #[serde(default)]
    trace_frames: bool,
    #[serde(default)]
    trace_history: bool,
    #[serde(default)]
    trace_mixed: bool,
    #[serde(default)]
    trace_proxy: bool,
}

type Order = Arc<Mutex<Vec<String>>>;

fn project_history(history: &HashMap<String, AssistantMessage>, part: Value) -> Message {
    if let Some(text) = part.as_str() {
        return Message::User(UserMessage {
            content: vec![InputContent::Text { text: text.into() }],
            timestamp_ms: 0,
        });
    }
    if let Some(content) = part.get("user") {
        return serde_json::from_value(json!({"role":"user", "content":content, "timestamp_ms":0}))
            .unwrap();
    }
    if let Some(key) = part["assistant"].as_str() {
        let mut message = history[key].clone();
        if let Some(signatures) = part["signatures"].as_array() {
            let mut signatures = signatures.iter();
            for content in &mut message.content {
                if let AssistantContent::Text { signature, .. } = content {
                    *signature = signatures.next().unwrap().as_str().map(str::to_owned);
                }
            }
            assert!(signatures.next().is_none());
        }
        return Message::Assistant(message);
    }
    if let Some(saved) = part["saved"].as_array() {
        let content: Vec<_> = saved
            .iter()
            .map(|block| {
                if let Some(thinking) = block["thinking"].as_str() {
                    json!({"type":"thinking", "thinking":thinking})
                } else {
                    json!({"type":"text", "text":block["text"], "signature":block["signature"]})
                }
            })
            .collect();
        let wire = part
            .get("wire")
            .cloned()
            .unwrap_or_else(|| json!("openai-codex-responses"));
        return serde_json::from_value(json!({
            "role":"assistant", "api":"OpenAi", "wire":wire,
            "provider":PROVIDER, "model":"gpt-5.4", "content":content, "stop_reason":"stop",
            "usage":opi_ai::stream::Usage::default(), "timestamp_ms":0,
        }))
        .unwrap();
    }
    let key = part["tool"].as_str().expect("tool result source");
    let tool = history[key]
        .content
        .iter()
        .find_map(|part| match part {
            AssistantContent::ToolCall { tool_call } => Some(tool_call),
            _ => None,
        })
        .expect("seed tool call");
    Message::ToolResult(ToolResultMessage {
        tool_call_id: tool.id.clone(),
        tool_name: tool.name.clone(),
        content: vec![OutputContent::Text {
            text: "fixture tool result".into(),
        }],
        details: None,
        is_error: false,
        not_executed: None,
        truncated: false,
        timestamp_ms: 0,
    })
}

async fn drain<E>(
    stream: &mut (impl Stream<Item = Result<AssistantStreamEvent, E>> + Unpin),
    order: &Order,
    cancel_on_start: bool,
    cancel_on_text: bool,
    cancel: &CancellationToken,
    record_error_delivery: bool,
) -> Vec<Value> {
    let mut events = Vec::new();
    while let Some(event) = stream.next().await {
        let Ok(event) = event else {
            events.push(json!(["error", null, null]));
            if record_error_delivery {
                order.lock().unwrap().push("event:error".into());
            }
            continue;
        };
        let event = serde_json::to_value(event).unwrap();
        let kind = event["type"].as_str().unwrap();
        let delta = event.get("delta").unwrap_or(&event["content"]);
        events.push(json!([kind, event["content_index"], delta]));
        order.lock().unwrap().push(format!("event:{kind}"));
        let point = match kind {
            "start" if cancel_on_start => "start",
            "text_delta" if cancel_on_text && delta == "B-2" => "text",
            _ => continue,
        };
        order.lock().unwrap().push(format!("cancel:{point}"));
        cancel.cancel();
    }
    events
}

async fn explicit_retries(
    models: &Models,
    request: Request,
    retries: u32,
    bound: Option<u64>,
    order: &Order,
    cancel_on_start: bool,
    observe_errors: bool,
) -> (Result<AssistantMessage, CallFailure>, Vec<u64>, bool) {
    let cancel = request.cancel.clone();
    let spec = request.model.clone();
    let prepared = models
        .prepare_simple_call_with_retry_limits(
            spec.as_str(),
            request,
            SimpleOptions::default(),
            retries,
            bound,
        )
        .await
        .unwrap();
    let mut delays = Vec::new();
    loop {
        let mut stream = prepared.start_attempt_with_telemetry().unwrap();
        drain(
            &mut stream,
            order,
            cancel_on_start,
            false,
            &cancel,
            observe_errors,
        )
        .await;
        let result = stream.result().await;
        let Some(admission) = prepared.retry_admission() else {
            return (result, delays, false);
        };
        if observe_errors {
            let mut order = order.lock().unwrap();
            let terminal = order.last_mut().expect("attempt terminal");
            assert_eq!(terminal, "event:error");
            *terminal = "attempt:error".into();
        }
        delays.push(admission.delay_ms);
        // The advanced entry gives its caller the delay. Keep the caller's
        // cancellation observable if a control run uses this scheduler.
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return (result, delays, true),
            _ = tokio::time::sleep(Duration::from_millis(admission.delay_ms)) => {}
        }
    }
}

async fn observe(
    models: &Models,
    model: &ModelInfo,
    chat_model: &ModelInfo,
    native: Option<&ChatApiHandle<CodexOptions>>,
    history: &mut HashMap<String, AssistantMessage>,
    step: Step,
    cancel: CancellationToken,
) -> Value {
    if step.op.as_deref() == Some("cleanup") {
        let report = models
            .cleanup_session_resources(step.session.as_deref())
            .await
            .unwrap();
        return json!({ "closed": report.closed_connections, "cleared": report.cleared_fallback_sessions,
                       "cancelled": report.cancelled_generations });
    }
    let order: Order = Arc::default();
    let payloads: Arc<Mutex<Vec<Value>>> = Arc::default();
    let raw_frames: Arc<Mutex<Vec<Value>>> = Arc::default();
    let cancel_on_start = step.cancel.as_deref() == Some("start");
    let cancel_on_text = step.cancel.as_deref() == Some("text");
    let cancel_on_miss = step.cancel.as_deref() == Some("missing");
    let cancel_backoff = step.cancel.as_deref() == Some("backoff");
    let trace_frames = step.trace_frames;
    let trace_mixed = step.trace_mixed;
    let observe_errors = trace_mixed || step.trace_proxy;
    let mut callbacks = RequestCallbacks::new()
        .with_on_payload(Arc::new({
            let (order, payloads) = (order.clone(), payloads.clone());
            move |body| {
                order.lock().unwrap().push("payload".into());
                payloads.lock().unwrap().push(body.clone());
                Ok(None)
            }
        }))
        .with_on_response(Arc::new({
            let (order, cancel) = (order.clone(), cancel.clone());
            move |status, _| {
                order.lock().unwrap().push(format!("response:{status}"));
                if cancel_backoff && status == 429 {
                    let (order, cancel) = (order.clone(), cancel.clone());
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        order.lock().unwrap().push("cancel:backoff".into());
                        cancel.cancel();
                    });
                }
                Ok(())
            }
        }))
        .with_on_raw(Arc::new({
            let (order, cancel, raw_frames) = (order.clone(), cancel.clone(), raw_frames.clone());
            move |event| {
                let mut order = order.lock().unwrap();
                let kind = event["type"].as_str().unwrap_or("chat.chunk");
                order.push(format!("raw:{kind}"));
                if trace_frames {
                    let frame = if kind == "chat.chunk" {
                        json!([
                            kind,
                            null,
                            null,
                            null,
                            event["choices"][0]["delta"]["content"],
                            event["id"]
                        ])
                    } else {
                        json!([
                            kind,
                            event["output_index"],
                            event.get("item_id").unwrap_or(&event["item"]["id"]),
                            event["content_index"],
                            event["delta"],
                            event["response"]["id"]
                        ])
                    };
                    if trace_mixed {
                        println!("{}", json!({ "decoded": frame }));
                    }
                    raw_frames.lock().unwrap().push(frame);
                }
                if cancel_on_miss && event["code"] == "previous_response_not_found" {
                    order.push("cancel:missing".into());
                    cancel.cancel();
                }
                Ok(())
            }
        }));
    if let Some(output) = step.transform_headers {
        let order = order.clone();
        callbacks = callbacks.with_header_transform(Arc::new(move |headers| {
            order.lock().unwrap().push("transform-headers".into());
            let mut merged: HashMap<_, _> = headers.iter().cloned().collect();
            merged.extend(output.clone());
            Ok(merged.into_iter().collect())
        }));
    }
    let chat = step.protocol.as_deref() == Some("chat");
    let mut selected = if chat {
        chat_model.clone()
    } else {
        model.clone()
    };
    if let Some(model) = step.model {
        selected.id = model;
    }
    let provider = if chat { "openai" } else { PROVIDER };
    let request = Request {
        projection: Default::default(),
        model: format!("{provider}:{}", selected.id),
        context: normalize_context(Context {
            system_prompt: Some(step.system.unwrap_or_else(|| "system prompt".into())),
            messages: step
                .history
                .into_iter()
                .map(|part| project_history(history, part))
                .collect(),
            tools: vec![ToolDef {
                name: "read".into(),
                description: "Read a file".into(),
                input_schema: json!({"type":"object"}),
                constrained_sampling: None,
            }],
        })
        .unwrap(),
        max_tokens: chat.then_some(4096),
        temperature: Some(0.2),
        sampling_params: None,
        thinking: ThinkingConfig {
            enabled: !chat,
            budget_tokens: None,
            level: if chat {
                ThinkingLevel::None
            } else {
                ThinkingLevel::High
            },
        },
        stop_sequences: Vec::new(),
        metadata: None,
        timeout: Some(Duration::from_secs(4)),
        extra_headers: step.headers.into_iter().collect(),
        cancel: cancel.clone(),
        callbacks,
        cache_retention: CacheRetention::Short,
        session_id: step.session,
        transport: match step.transport.as_deref() {
            Some("sse") => TransportPreference::Sse,
            Some("websocket") => TransportPreference::Websocket,
            Some("websocket-cached") => TransportPreference::WebsocketCached,
            Some("auto") | None => TransportPreference::Auto,
            other => panic!("unexpected transport {other:?}"),
        },
        telemetry_context: None,
    };
    let mut events = Vec::new();
    let (result, delays, cancelled_in_scheduler) = if let Some(retries) = step.retries {
        explicit_retries(
            models,
            request,
            retries,
            step.retry_cap,
            &order,
            cancel_on_start,
            observe_errors,
        )
        .await
    } else {
        let record = ChatModelRecord::new(provider, selected);
        let mut call = if let Some(native) = native {
            let mut options = CodexOptions::default();
            options.websocket_connect_timeout = step.connect_ms.map(Duration::from_millis);
            options.reasoning_effort = Some(CodexReasoningEffort::High);
            models.stream(record, request, native.options(options))
        } else {
            models.stream_simple(record, request, SimpleOptions::default())
        };
        events = drain(
            &mut call,
            &order,
            cancel_on_start,
            cancel_on_text,
            &cancel,
            observe_errors,
        )
        .await;
        (call.result_after_cleanup().await, Vec::new(), false)
    };
    if !observe_errors && result.is_err() {
        order.lock().unwrap().push("event:error".into());
    }
    let message = result.as_ref().unwrap_or_else(|error| error.message());
    history.insert(step.step, message.clone());
    let text: Vec<&str> = message
        .content
        .iter()
        .filter_map(|part| match part {
            AssistantContent::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    let tools: Vec<_> = message
        .content
        .iter()
        .filter_map(|part| match part {
            AssistantContent::ToolCall { tool_call } => Some(json!({
                "id": tool_call.id, "name": tool_call.name,
                "args": serde_json::from_str::<Value>(&tool_call.arguments).unwrap(),
            })),
            _ => None,
        })
        .collect();
    let mut report = json!({
        "order": *order.lock().unwrap(), "payloads": *payloads.lock().unwrap(),
        "stop": if cancelled_in_scheduler { json!("aborted") } else { json!(message.stop_reason) },
        "responseId": message.response_id, "text": text, "tools": tools,
        "usage": [Some(u64::from(message.usage.input_tokens)), Some(u64::from(message.usage.output_tokens)),
                  Some(u64::from(message.usage.cache_read_tokens)), message.usage.total_tokens],
        "error": result.as_ref().err().map(|error| error.cause().to_string()),
        "detail": message.error_message,
        "diagnostics": message.diagnostics, "retryAdmissions": delays,
        "cancelledInScheduler": cancelled_in_scheduler,
    });
    if trace_frames {
        report["events"] = json!(events);
        report["rawFrames"] = json!(*raw_frames.lock().unwrap());
        report["signatures"] = json!(
            message
                .content
                .iter()
                .filter_map(|part| match part {
                    AssistantContent::Text { signature, .. } => Some(signature),
                    _ => None,
                })
                .collect::<Vec<_>>()
        );
    }
    if step.trace_history {
        report["identity"] = json!([message.provider, message.wire, message.model]);
    }
    if trace_mixed {
        report["content"] = json!(
            message
                .content
                .iter()
                .map(|part| match part {
                    AssistantContent::Text { text, signature } => json!(["text", text, signature]),
                    AssistantContent::ToolCall { tool_call } => json!([
                        "toolCall",
                        tool_call.id,
                        tool_call.name,
                        serde_json::from_str::<Value>(&tool_call.arguments).unwrap()
                    ]),
                    _ => panic!("unexpected content in the mixed WebSocket fixture"),
                })
                .collect::<Vec<_>>()
        );
    }
    report
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let mut args = std::env::args().skip(1);
    let port: u16 = args.next().unwrap().parse().unwrap();
    let bearer = Arc::new(Bearer::default());
    let model = ModelInfo::new(
        "gpt-5.4",
        "GPT-5.4",
        WireApi::OpenAiCodexResponses,
        ModelCapabilities::new(272_000, 128_000)
            .with_images(true)
            .with_streaming(true)
            .with_thinking(true),
    );
    let mut alternate = model.clone();
    alternate.id = "gpt-5.4-mini".into();
    let proxy_origin = std::env::var("OPI_CODEX_CONTINUATION_ORIGIN").ok();
    let via_proxy = proxy_origin.is_some();
    let client = Arc::new(if via_proxy {
        let ca =
            std::fs::read(std::env::var_os("NODE_EXTRA_CA_CERTS").expect("fixture CA")).unwrap();
        HttpClientBuilder::new()
            .proxy(proxy_from_env())
            .tls(TlsOptions::new().with_explicit_roots_pem(&ca).unwrap())
            .redirects(RedirectPolicy::None)
            .build()
            .unwrap()
    } else {
        HttpClient::new()
    });
    let provider = OpenAiCodexResponsesProvider::new(
        Some(proxy_origin.unwrap_or_else(|| format!("http://127.0.0.1:{port}/fixture"))),
        vec![model.clone(), alternate],
        client.clone(),
    );
    let chat = OpenAiChatProvider::with_client(
        Some(format!("http://127.0.0.1:{port}")),
        "openai".into(),
        Vec::new(),
        client,
    );
    let chat_model = opi_ai::providers::openai::model_catalog()
        .into_iter()
        .find(|model| model.id == "gpt-4o")
        .unwrap();
    let mut models = Models::new();
    let native = if args.next().is_some() {
        Some(
            models
                .register_chat_api(
                    Arc::new(CodexChatApi::new(Arc::new(provider), model.clone()).unwrap()),
                    bearer.clone(),
                    AuthProvenanceSource::Static,
                )
                .unwrap(),
        )
    } else {
        models
            .register_route(
                Box::new(provider),
                bearer.clone(),
                AuthProvenanceSource::Static,
                Default::default(),
            )
            .unwrap();
        None
    };
    models
        .register_route(
            Box::new(chat),
            Arc::new(StaticAuthResolver::new(
                AuthScheme::Bearer,
                "fixture-chat".into(),
            )),
            AuthProvenanceSource::Static,
            Default::default(),
        )
        .unwrap();
    let (send, mut commands) = tokio::sync::mpsc::channel(1);
    tokio::task::spawn_blocking(move || {
        let mut active: Option<CancellationToken> = None;
        for line in std::io::stdin().lock().lines() {
            let line = line.unwrap();
            if line == "abort" {
                active.as_ref().expect("active call").cancel();
                continue;
            }
            let token = CancellationToken::new();
            active = Some(token.clone());
            if send
                .blocking_send((serde_json::from_str::<Step>(&line).unwrap(), token))
                .is_err()
            {
                break;
            }
        }
    });
    let mut history = HashMap::new();
    while let Some((step, token)) = commands.recv().await {
        *bearer.0.lock().unwrap() = Some(step.credential.clone());
        let report = tokio::time::timeout(
            Duration::from_secs(8),
            observe(
                &models,
                &model,
                &chat_model,
                native.as_ref(),
                &mut history,
                step,
                token,
            ),
        )
        .await
        .expect("fixture call settled");
        println!("{report}");
        std::io::stdout().flush().unwrap();
    }
}
