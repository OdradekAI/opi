//! Release consumer of the public Bedrock native and prepared SDK entries.
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt as _;
use opi_ai::api::bedrock::{BedrockConverseStreamChatApi, BedrockOptions, BedrockToolChoice};
use opi_ai::auth::{AuthResolver, AwsSigV4Credentials, ResolvedAuth};
use opi_ai::callbacks::{CallbackError, RequestCallbacks};
use opi_ai::constrained_sampling::{ConstrainedSampling, StrictPreference};
use opi_ai::http::{HttpClient, HttpClientBuilder, TlsOptions};
use opi_ai::message::{
    AssistantContent, AssistantMessage, InputContent, Message, ToolDef, UserMessage,
};
use opi_ai::provider::{CacheRetention, ProviderError, Request};
use opi_ai::providers::bedrock::BedrockProvider;
use opi_ai::retry::smithy::{SmithyClock, SmithyRetryConfig, SmithyRetryMode};
use opi_ai::retry::{AcquisitionPolicy, RetrySourcePolicy};
use opi_ai::stream::{AssistantStreamEvent, CallFailure};
use opi_ai::transcript::{Context, normalize_context};
use opi_ai::{BoxAuthFuture, ChatModelRecord, Models};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct Observation {
    order: Vec<String>,
    raw: Vec<String>,
    stream: Vec<&'static str>,
    metadata: Vec<Value>,
    tail: Option<Value>,
}

type Trace = Arc<Mutex<Observation>>;

struct FixtureCredentials(ResolvedAuth);

impl AuthResolver for FixtureCredentials {
    fn resolve(&self) -> BoxAuthFuture<'_, Result<ResolvedAuth, ProviderError>> {
        Box::pin(async { Ok(self.0.clone()) })
    }
}

fn cancel(trace: &Trace, token: &CancellationToken) {
    trace.lock().unwrap().order.push("cancel".into());
    token.cancel();
}

fn observe_event(
    trace: &Trace,
    event: &AssistantStreamEvent,
    token: &CancellationToken,
    cancel_on_delta: bool,
) {
    use AssistantStreamEvent::*;
    let name = match event {
        Start { .. } => "start",
        TextStart { .. } => "text_start",
        TextDelta { .. } => "text_delta",
        TextEnd { .. } => "text_end",
        Done { .. } => "done",
        other => panic!("unexpected fixture event {other:?}"),
    };
    trace.lock().unwrap().stream.push(name);
    if cancel_on_delta && name == "text_delta" {
        cancel(trace, token);
    }
}

fn report_message(message: &AssistantMessage) -> Value {
    let text: String = message
        .content
        .iter()
        .filter_map(|part| match part {
            AssistantContent::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    json!({
        "stop": message.stop_reason, "rawStop": message.raw_stop_reason,
        "text": text, "usage": [message.usage.input_tokens, message.usage.output_tokens],
        "error": message.error_message,
    })
}

fn report_failure(failure: &CallFailure) -> Value {
    let mut terminal = report_message(failure.message());
    terminal["cause"] = json!(opi_ai::errors::extract_diagnostic_error(failure.cause()));
    terminal
}

fn request(step: &Value, fixture: &Value, trace: &Trace) -> Request {
    let patch = step["patch"].as_object().cloned();
    let fail_tail = step["failTail"] == true;
    let backoff_cancel = step["cancel"] == "backoff";
    let token = CancellationToken::new();
    let callbacks = RequestCallbacks::new()
        .with_async_on_payload({
            let trace = trace.clone();
            move |mut body| {
                let trace = trace.clone();
                let patch = patch.clone();
                async move {
                    let mut observed = trace.lock().unwrap();
                    observed.order.push("payload".into());
                    observed.metadata.push(body["requestMetadata"].clone());
                    Ok(patch.map(|patch| {
                        body.as_object_mut().unwrap().extend(patch);
                        body
                    }))
                }
            }
        })
        .with_async_on_response({
            let trace = trace.clone();
            let token = token.clone();
            move |status, _| {
                let trace = trace.clone();
                let token = token.clone();
                async move {
                    trace.lock().unwrap().order.push(format!("http:{status}"));
                    if backoff_cancel && status == 503 {
                        tokio::spawn(async move {
                            tokio::time::sleep(Duration::from_millis(80)).await;
                            cancel(&trace, &token);
                        });
                    }
                    Ok(())
                }
            }
        })
        .with_async_on_raw({
            let trace = trace.clone();
            move |mut frame| {
                let trace = trace.clone();
                async move {
                    let kind = frame["type"].as_str().unwrap().to_owned();
                    let mut observed = trace.lock().unwrap();
                    if kind == "metadata" {
                        frame.as_object_mut().unwrap().remove("type");
                        observed.tail = Some(frame);
                    }
                    observed.raw.push(kind);
                    if fail_tail && observed.tail.is_some() {
                        return Err(CallbackError::new("fixture tail observer"));
                    }
                    Ok(())
                }
            }
        });
    let strict = step["strict"] == true;
    let choose_tool = step["toolChoice"] == true;
    let tools = if strict || choose_tool {
        vec![ToolDef {
            name: "lookup".into(),
            description: "lookup".into(),
            input_schema: fixture["schema"].clone(),
            constrained_sampling: strict.then_some(ConstrainedSampling::JsonSchema {
                strict: StrictPreference::Prefer,
            }),
        }]
    } else {
        vec![]
    };
    Request {
        projection: Default::default(),
        transport: Default::default(),
        model: step["model"].as_str().unwrap().to_owned(),
        context: normalize_context(Context {
            system_prompt: None,
            tools,
            messages: vec![Message::User(UserMessage {
                content: vec![InputContent::Text {
                    text: "fixture".into(),
                }],
                timestamp_ms: 0,
            })],
        })
        .unwrap(),
        max_tokens: Some(fixture["maxTokens"].as_u64().unwrap()),
        temperature: choose_tool.then_some(0.25),
        sampling_params: Default::default(),
        thinking: Default::default(),
        stop_sequences: vec![],
        metadata: None,
        cancel: token,
        timeout: None,
        extra_headers: vec![(
            "x-fixture-case".into(),
            format!("rust/{}", step["id"].as_str().unwrap()),
        )],
        cache_retention: CacheRetention::Disabled,
        session_id: Some(format!(
            "native-fixture/{}",
            step["cleanup"].as_str().or(step["id"].as_str()).unwrap()
        )),
        telemetry_context: None,
        callbacks,
    }
}

fn scripted_clock(step: &Value) -> Arc<Mutex<VecDeque<u64>>> {
    if step["adaptive"] == true {
        let mut millis = vec![100_000; 3]; // Cursor and construction.
        let sends = step["replies"].as_array().unwrap().len() as u64;
        for index in 0..sends {
            let now = 100_000 + 2_500 * index;
            if index > 0 {
                millis.push(now); // The enabled bucket has refilled before each retry.
            }
            millis.extend([now; 3]); // The response updates the limiter.
        }
        return Arc::new(Mutex::new(
            millis.into_iter().map(|ms| ms * 1_000_000).collect(),
        ));
    }
    // The manual clock advances before reading. Seed its cursor, then
    // sample construction twice, first throttle three times, the retry
    // gate, the next rejection three times, and the rebuilt send gate.
    let next = match step["cancel"].as_str() {
        Some("retry") => [100_000; 5],
        Some("recheck") => [100_000, 100_250, 100_250, 100_250, 100_250],
        Some("after") => [102_500, 102_500, 102_500, 102_500, 105_000],
        _ => [102_500; 5],
    };
    Arc::new(Mutex::new(
        [100_000; 6]
            .into_iter()
            .chain(next)
            .map(|ms| ms * 1_000_000)
            .collect(),
    ))
}

async fn controlled_call(
    models: &Models,
    spec: &str,
    mut request: Request,
    config: SmithyRetryConfig,
    seed: u64,
    trace: &Trace,
    step: &Value,
) -> (Value, Vec<u64>, Vec<usize>) {
    request.model = spec.into();
    let cancel_at = step["cancel"].as_str();
    let token = request.cancel.clone();
    let clock = scripted_clock(step);
    let initial_ticks = clock.lock().unwrap().len();
    let prepared = models
        .prepare_call_with_policy(
            spec,
            request,
            AcquisitionPolicy {
                jitter_seed: Some(seed),
                smithy_clock: SmithyClock::Manual(clock.clone()),
                source: RetrySourcePolicy::Smithy(config),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let mut backoffs = Vec::new();
    let mut reads_at_admission = Vec::new();
    let mut gate = match cancel_at {
        Some("retry") => Some(6),
        Some("recheck") => Some(7),
        Some("before") => Some(10),
        _ => None,
    };
    let terminal = loop {
        let mut attempt = prepared.start_attempt_with_telemetry().unwrap();
        let mut outcome = None;
        loop {
            let item = tokio::select! {
                biased;
                _ = async {
                    let target = gate.unwrap();
                    while initial_ticks - clock.lock().unwrap().len() < target {
                        tokio::task::yield_now().await;
                    }
                }, if gate.is_some() => {
                    gate = None;
                    trace.lock().unwrap().order.push("gate".into());
                    cancel(trace, &token);
                    continue;
                }
                item = attempt.next() => item,
            };
            let Some(item) = item else { break };
            match item {
                Ok(event) => {
                    observe_event(trace, &event, &token, cancel_at == Some("after"));
                    if let AssistantStreamEvent::Done { message, .. } = event {
                        outcome = Some(report_message(&message));
                    }
                }
                Err(failure) => {
                    outcome = Some(report_failure(&failure));
                    break;
                }
            }
        }
        drop(attempt);
        if let Some(admission) = prepared.retry_admission()
            && !token.is_cancelled()
        {
            reads_at_admission.push(initial_ticks - clock.lock().unwrap().len());
            backoffs.push(admission.delay_ms);
            // No HTTP attempt is active while advancing the SDK's readiness
            // clock. HTTP and TLS deadlines always use the live runtime.
            tokio::time::pause();
            tokio::time::advance(Duration::from_millis(admission.delay_ms + 1)).await;
            tokio::time::resume();
        } else if prepared.strict_variant_admission().is_none() || token.is_cancelled() {
            break outcome.expect("terminal event or error");
        }
    };
    if terminal["stop"] == "error" || terminal["stop"] == "aborted" {
        trace.lock().unwrap().stream.push("error");
    }
    (terminal, backoffs, reads_at_admission)
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let [manifest, h1_origin, h2_origin, duplicate_origin, ca, env] = args.as_slice() else {
        panic!("expected cases, three loopback origins, CA and synthetic environment");
    };
    for origin in [h1_origin, h2_origin, duplicate_origin] {
        assert!(
            origin
                .strip_prefix("https://127.0.0.1:")
                .unwrap()
                .parse::<u16>()
                .unwrap()
                > 0
        );
    }
    let fixture: Value = serde_json::from_slice(&std::fs::read(manifest).unwrap()).unwrap();
    let env: BTreeMap<String, String> = serde_json::from_str(env).unwrap();
    let resolver = Arc::new(FixtureCredentials(ResolvedAuth::aws_sigv4(
        AwsSigV4Credentials::new(
            env["AWS_ACCESS_KEY_ID"].clone().into(),
            env["AWS_SECRET_ACCESS_KEY"].clone().into(),
            &env["AWS_REGION"],
        )
        .with_session_token(Some(env["AWS_SESSION_TOKEN"].clone().into())),
        Default::default(),
    )));
    let http: Arc<HttpClient> = Arc::new(
        HttpClientBuilder::new()
            .tls(
                TlsOptions::new()
                    .with_extra_roots_pem(&std::fs::read(ca).unwrap())
                    .unwrap(),
            )
            .build()
            .unwrap(),
    );
    let catalog = BedrockProvider::new(Some(h1_origin.clone()), http.clone());
    use opi_ai::provider::Provider as _;
    let mut rows = serde_json::Map::new();
    let mut collections = BTreeMap::new();
    for step in fixture["cases"].as_array().unwrap() {
        let http2 = step["http2"] == true;
        let origin = if step["repeatedStandard"] == true {
            duplicate_origin
        } else if http2 {
            h2_origin
        } else {
            h1_origin
        };
        let trace = Trace::default();
        let request = request(step, &fixture, &trace);
        let model = catalog
            .models()
            .iter()
            .find(|model| model.id == request.model)
            .unwrap();
        let cancel_at = step["cancel"].as_str();
        let adaptive = cancel_at.is_some_and(|mode| mode != "backoff")
            || step["cleanup"].is_string()
            || step["adaptive"] == true;
        let config = SmithyRetryConfig {
            mode: if adaptive {
                SmithyRetryMode::Adaptive
            } else {
                SmithyRetryMode::Standard
            },
            max_attempts: step["maxAttempts"].as_u64().unwrap().try_into().unwrap(),
            smithy_2026: true,
        };
        let profile = || {
            BedrockProvider::new(Some(origin.clone()), http.clone())
                .with_retry_config(config.clone())
        };
        let (terminal, backoffs, reads_at_admission) = if step["controlled"] == true {
            let models = collections
                .entry((adaptive, config.max_attempts, origin))
                .or_insert_with(|| {
                    let mut models = Models::new();
                    models
                        .register_route(
                            Box::new(profile()),
                            resolver.clone(),
                            opi_ai::AuthProvenanceSource::Static,
                            Default::default(),
                        )
                        .unwrap();
                    models
                });
            if step["cleanup"].is_string() {
                models
                    .cleanup_session_resources(request.session_id.as_deref())
                    .await
                    .unwrap();
                trace.lock().unwrap().order.push("cleanup".into());
            }
            controlled_call(
                models,
                &format!("bedrock:{}", model.id),
                request,
                config,
                fixture["seed"].as_u64().unwrap(),
                &trace,
                step,
            )
            .await
        } else {
            let mut models = Models::new();
            let adapter =
                BedrockConverseStreamChatApi::new(Arc::new(profile()), model.clone()).unwrap();
            let handle = models
                .register_chat_api_route(
                    Arc::new(adapter),
                    resolver.clone(),
                    opi_ai::AuthProvenanceSource::Static,
                )
                .unwrap();
            let mut options = BedrockOptions::default();
            if let Some(metadata) = step["metadata"].as_object() {
                options = options.with_request_metadata(
                    metadata
                        .iter()
                        .map(|(key, value)| (key.clone(), value.as_str().unwrap().to_owned()))
                        .collect(),
                );
            }
            if step["toolChoice"] == true {
                options.tool_choice = Some(BedrockToolChoice::Named("lookup".into()));
            }
            let token = request.cancel.clone();
            let mut call = models.stream(
                ChatModelRecord::new("bedrock", model.clone()),
                request,
                handle.options(options),
            );
            while let Some(item) = call.next().await {
                match item {
                    Ok(event) => observe_event(&trace, &event, &token, false),
                    Err(_) => trace.lock().unwrap().stream.push("error"),
                }
            }
            let result = call.result_after_cleanup().await;
            let terminal = match result {
                Ok(message) => report_message(&message),
                Err(failure) => report_failure(&failure),
            };
            (terminal, Vec::new(), Vec::new())
        };
        if cancel_at == Some("after") {
            let url = format!("{origin}/released/rust/{}", step["id"].as_str().unwrap());
            let response = http.client().get(url).send().await.unwrap();
            assert_eq!(response.status().as_u16(), 204);
        }
        let trace = trace.lock().unwrap();
        rows.insert(step["id"].as_str().unwrap().into(), json!({
            "order": trace.order, "raw": trace.raw, "stream": trace.stream, "metadata": trace.metadata,
            "tail": trace.tail, "terminal": terminal, "backoffs": backoffs, "readsAtAdmission": reads_at_admission,
        }));
    }
    println!("{}", Value::Object(rows));
}
