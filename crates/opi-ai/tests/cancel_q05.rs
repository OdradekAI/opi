//! Public SDK consumer for the paired Q05 cancellation performance run.

use std::future::poll_fn;
use std::io::{self, BufRead, Write};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU16, Ordering};
use std::task::Poll;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use futures_util::future::join_all;
use opi_ai::callbacks::RequestCallbacks;
use opi_ai::message::{AssistantContent, AssistantMessage};
use opi_ai::provider::{CacheRetention, ProviderError, Request};
use opi_ai::stream::{AssistantStreamEvent, StopReason};
use opi_ai::test_support::faux::{FauxOptions, FauxProvider, FauxResponse};
use opi_ai::transcript::{Context, normalize_context};
use opi_ai::{ApiId, ChatCall, Models, SimpleOptions};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::oneshot;
use tokio::time::Sleep;

#[cfg(feature = "provider-openai-chat")]
#[path = "cancel_q05/wire.rs"]
mod cancel_q05_wire;

#[derive(Deserialize)]
struct Fixture {
    factory_timer_ms: u64,
    #[cfg(feature = "provider-openai-chat")]
    api_key: String,
    #[cfg(feature = "provider-openai-chat")]
    prompt: String,
    #[cfg(feature = "provider-openai-chat")]
    prefix: String,
    #[cfg(feature = "provider-openai-chat")]
    max_tokens: u64,
    #[cfg(feature = "provider-openai-chat")]
    sse: String,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Scenario {
    FauxFactory,
    #[cfg(feature = "provider-openai-chat")]
    OpenaiChatSse,
}

#[derive(Deserialize)]
struct Batch {
    scenario: Scenario,
    concurrency: usize,
    requests: usize,
    trace: bool,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Command {
    Batch(Batch),
    Finish,
}

/// Release the actual registered timer before recording completion.
struct FactoryTimer {
    timer: Option<Pin<Box<Sleep>>>,
    released: Option<oneshot::Sender<Instant>>,
}

impl Drop for FactoryTimer {
    fn drop(&mut self) {
        drop(self.timer.take());
        let _ = self.released.take().unwrap().send(Instant::now());
    }
}

async fn faux_lane(fixture: &Fixture, count: usize, trace: bool) -> Vec<Sample> {
    let faux = FauxProvider::new(FauxOptions {
        api: Some(ApiId::new("faux:q05-cancel")),
        ..Default::default()
    });
    let mut models = Models::new();
    faux.register(&mut models).unwrap();
    let mut samples = Vec::with_capacity(count);
    let hold = Duration::from_millis(fixture.factory_timer_ms);
    for _ in 0..count {
        let (entered, ready) = oneshot::channel();
        let (released, receipt) = oneshot::channel();
        faux.set_responses([FauxResponse::factory(move |_| async move {
            let mut timer = FactoryTimer {
                timer: Some(Box::pin(tokio::time::sleep(hold))),
                released: Some(released),
            };
            poll_fn(|cx| {
                assert!(timer.timer.as_mut().unwrap().as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            entered.send(()).unwrap();
            timer.timer.as_mut().unwrap().await;
            panic!("the watchdog timer fired before the factory was cancelled");
        })]);
        let (request, status) = traced_request("faux:faux-1".into(), Context::default());
        let cancel = request.cancel.clone();
        let call = models.stream_simple(faux.default_model(), request, SimpleOptions::default());
        ready.await.unwrap();
        assert_eq!(status.load(Ordering::Relaxed), 200);
        let began = Instant::now();
        cancel.cancel();
        let outcome = cancelled(call, Vec::new(), "").await;
        let freed = receipt.await.unwrap();
        assert!(freed <= outcome.terminal_observed);
        assert_eq!(faux.pending_response_count(), 0);
        samples.push(Sample::new(began, freed, outcome, Value::Null, trace));
    }
    assert_eq!(faux.state().call_count, count);
    samples
}

fn traced_request(model: String, context: Context) -> (Request, Arc<AtomicU16>) {
    let status = Arc::new(AtomicU16::new(0));
    let observed = status.clone();
    let callbacks = RequestCallbacks::new().with_on_response(Arc::new(move |code, _| {
        assert_eq!(
            observed.swap(code, Ordering::Relaxed),
            0,
            "duplicate response callback"
        );
        Ok(())
    }));
    let request = Request {
        model,
        context: normalize_context(context).unwrap(),
        projection: Default::default(),
        transport: Default::default(),
        max_tokens: None,
        temperature: None,
        sampling_params: None,
        thinking: Default::default(),
        stop_sequences: Vec::new(),
        metadata: None,
        cancel: Default::default(),
        timeout: None,
        extra_headers: Vec::new(),
        cache_retention: CacheRetention::Disabled,
        session_id: None,
        telemetry_context: None,
        callbacks,
    };
    (request, status)
}

struct Outcome {
    events: Vec<Value>,
    message: AssistantMessage,
    terminal_observed: Instant,
    result_observed: Instant,
}

async fn cancelled(mut call: ChatCall, mut events: Vec<Value>, prefix: &str) -> Outcome {
    if !prefix.is_empty() {
        let event = call.next().await.unwrap().unwrap();
        assert!(
            matches!(event, AssistantStreamEvent::TextEnd { content_index: 0, content, .. } if content == prefix)
        );
        events.push(json!(["text_end", 0, prefix]));
    }
    let event = call.next().await.unwrap().unwrap_err();
    let terminal_observed = Instant::now();
    assert!(matches!(event.cause(), ProviderError::Cancelled));
    let message = event.message();
    let reason = message.stop_reason;
    assert_eq!(reason, StopReason::Aborted);
    assert!(
        call.next().await.is_none(),
        "event after cancellation terminal"
    );
    let result = call.result().await.unwrap_err();
    let result_observed = Instant::now();
    assert!(matches!(result.cause(), ProviderError::Cancelled));
    let (final_message, _) = result.into_parts();
    assert_eq!(message.content, final_message.content);
    assert_eq!(message.usage, final_message.usage);
    assert_eq!(final_message.stop_reason, StopReason::Aborted);
    match final_message.content.as_slice() {
        [] if prefix.is_empty() => {}
        [AssistantContent::Text { text, .. }] if text == prefix => {}
        content => panic!("unexpected cancelled content {content:?}"),
    }
    assert_eq!(final_message.usage.input_tokens, 0);
    assert_eq!(final_message.usage.output_tokens, 0);
    assert_eq!(final_message.usage.cache_read_tokens, 0);
    assert_eq!(final_message.usage.cache_write_tokens, 0);
    assert_eq!(final_message.usage.cost.total, 0.0);
    events.push(json!(["error", reason]));
    Outcome {
        events,
        message: final_message,
        terminal_observed,
        result_observed,
    }
}

struct Sample {
    latency: u64,
    release_before_terminal: bool,
    release_before_result: bool,
    trace: Option<Value>,
}

impl Sample {
    fn new(began: Instant, freed: Instant, outcome: Outcome, wire: Value, trace: bool) -> Self {
        assert!(freed >= began, "resource closed before cancellation");
        let message = outcome.message;
        let usage = &message.usage;
        let cost = &usage.cost;
        let trace = trace.then(|| {
            json!({
                "response_status": 200, "events": outcome.events, "eof": true,
                "delivery": "typed-Cancelled", "stop": message.stop_reason,
            "api": message.api, "provider": message.provider, "model": message.model,
            "response_id": message.response_id,
                "text": message.content.iter().map(|item| match item {
                    AssistantContent::Text { text, .. } => text.as_str(),
                    _ => panic!("unexpected content kind"),
                }).collect::<Vec<_>>(),
                "usage": [usage.input_tokens, usage.output_tokens, usage.cache_read_tokens,
                          usage.cache_write_tokens, usage.total_tokens.unwrap_or(0)],
                "raw_total_tokens": usage.total_tokens,
                "cost": [cost.input_cost, cost.output_cost, cost.cache_read_cost,
                         cost.cache_write_cost, cost.total],
                "error": message.error_message, "wire": wire,
            })
        });
        Self {
            latency: (freed - began).as_nanos().try_into().unwrap(),
            release_before_terminal: freed <= outcome.terminal_observed,
            release_before_result: freed <= outcome.result_observed,
            trace,
        }
    }
}

async fn run(batch: Batch, fixture: &Fixture) -> Value {
    assert!(batch.concurrency > 0 && batch.requests.is_multiple_of(batch.concurrency));
    let count = batch.requests / batch.concurrency;
    let samples: Vec<_> = join_all((0..batch.concurrency).map(|_| async {
        match batch.scenario {
            Scenario::FauxFactory => faux_lane(fixture, count, batch.trace).await,
            #[cfg(feature = "provider-openai-chat")]
            Scenario::OpenaiChatSse => cancel_q05_wire::lane(fixture, count, batch.trace).await,
        }
    }))
    .await
    .into_iter()
    .flatten()
    .collect();
    json!({
        "latencies_ns": samples.iter().map(|sample| sample.latency).collect::<Vec<_>>(),
        "release_before_terminal": samples.iter().filter(|sample| sample.release_before_terminal).count(),
        "release_before_result": samples.iter().filter(|sample| sample.release_before_result).count(),
        "traces": samples.into_iter().filter_map(|sample| sample.trace).collect::<Vec<_>>(),
    })
}

fn emit(value: Value) {
    let mut output = io::stdout().lock();
    writeln!(output, "CANCEL_Q05 {value}").unwrap();
    output.flush().unwrap();
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "run with the paired Pi Q05 cancellation driver"]
async fn observe_cancel_q05() {
    let mut commands = io::stdin().lock().lines();
    let fixture = serde_json::from_str(&commands.next().unwrap().unwrap()).unwrap();
    emit(json!({
        "ready": true, "debug_assertions": cfg!(debug_assertions),
        "openai_chat_sse": cfg!(feature = "provider-openai-chat"),
    }));
    for command in commands {
        match serde_json::from_str(&command.unwrap()).unwrap() {
            Command::Batch(batch) => emit(run(batch, &fixture).await),
            Command::Finish => {
                emit(json!({"finished": true}));
                return;
            }
        }
    }
    panic!("controller exited before finish");
}
