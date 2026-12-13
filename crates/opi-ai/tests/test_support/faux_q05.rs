use std::io::{self, BufRead, Write};
use std::time::Instant;

use futures_util::StreamExt;
use futures_util::future::join_all;
use opi_ai::message::{AssistantContent, AssistantMessage, InputContent, Message, UserMessage};
use opi_ai::provider::{CacheRetention, Request};
use opi_ai::stream::{AssistantStreamEvent, StopReason};
use opi_ai::test_support::faux::{FauxOptions, FauxProvider, faux_assistant_message, faux_text};
use opi_ai::transcript::{Context, normalize_context};
use opi_ai::{ApiId, ApiKind, ChatModelRecord, Models, SimpleOptions};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
struct Workload {
    prompt: String,
    text: String,
    token_size: usize,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Mode {
    Complete,
    Stream,
}

#[derive(Deserialize)]
struct Batch {
    mode: Mode,
    concurrency: usize,
    requests: usize,
    trace: bool,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Command {
    Prepare(Batch),
    Run,
    Samples,
    Finish,
}

struct Consumer {
    faux: FauxProvider,
    models: Models,
    record: ChatModelRecord,
    prompt: Message,
    text: String,
}

impl Consumer {
    fn new(workload: Workload) -> Self {
        let faux = FauxProvider::new(FauxOptions {
            api: Some(ApiId::new("faux:q05")),
            token_size: (Some(workload.token_size), Some(workload.token_size)),
            ..Default::default()
        });
        let mut models = Models::new();
        faux.register(&mut models).unwrap();
        let record = faux.default_model();
        let prompt = Message::User(UserMessage {
            content: vec![InputContent::Text {
                text: workload.prompt,
            }],
            timestamp_ms: 0,
        });
        Self {
            faux,
            models,
            record,
            prompt,
            text: workload.text,
        }
    }

    fn prepare(&self, count: usize) {
        assert_eq!(self.faux.pending_response_count(), 0);
        let template = faux_assistant_message([faux_text(self.text.as_str())]);
        self.faux
            .set_responses((0..count).map(|_| template.clone().into()));
    }

    fn request(&self) -> Request {
        Request {
            model: "faux:faux-1".into(),
            context: normalize_context(Context {
                messages: vec![self.prompt.clone()],
                ..Default::default()
            })
            .unwrap(),
            projection: Default::default(),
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
            callbacks: Default::default(),
            telemetry_context: None,
            transport: Default::default(),
        }
    }

    async fn one(&self, mode: Mode, trace: bool) -> (u64, Option<Value>) {
        let mut events = Vec::new();
        let mut joined = String::new();
        let began = Instant::now();
        let message = match mode {
            Mode::Complete => self
                .models
                .complete_simple(
                    self.record.clone(),
                    self.request(),
                    SimpleOptions::default(),
                )
                .await
                .unwrap(),
            Mode::Stream => {
                let mut call = self.models.stream_simple(
                    self.record.clone(),
                    self.request(),
                    SimpleOptions::default(),
                );
                while let Some(event) = call.next().await {
                    let event = event.unwrap();
                    if let AssistantStreamEvent::TextDelta { delta, .. } = &event {
                        joined.push_str(delta);
                    }
                    if trace {
                        events.push(event_trace(&event));
                    }
                }
                call.result().await.unwrap()
            }
        };
        let elapsed = began.elapsed().as_nanos().try_into().unwrap();
        let text = message_text(&message);
        assert_eq!(text, self.text);
        assert_eq!(message.stop_reason, StopReason::Stop);
        if matches!(mode, Mode::Stream) {
            assert_eq!(joined, text);
        }
        (
            elapsed,
            trace.then(|| json!({"events": events, "result": message_trace(&message)})),
        )
    }

    async fn run(&self, batch: Batch) -> (u64, Vec<u64>, Vec<Value>) {
        assert!(batch.concurrency > 0 && batch.requests.is_multiple_of(batch.concurrency));
        let calls_before = self.faux.state().call_count;
        let began = Instant::now();
        let lanes = join_all((0..batch.concurrency).map(|_| async {
            let count = batch.requests / batch.concurrency;
            let mut lane = Vec::with_capacity(count);
            for _ in 0..count {
                lane.push(self.one(batch.mode, batch.trace).await);
            }
            lane
        }))
        .await;
        let wall_ns = began.elapsed().as_nanos().try_into().unwrap();
        assert_eq!(self.faux.state().call_count - calls_before, batch.requests);
        assert_eq!(self.faux.pending_response_count(), 0);
        let mut samples = Vec::with_capacity(batch.requests);
        let mut traces = Vec::new();
        for (time, trace) in lanes.into_iter().flatten() {
            samples.push(time);
            traces.extend(trace);
        }
        (wall_ns, samples, traces)
    }
}

fn message_text(message: &AssistantMessage) -> &str {
    let [AssistantContent::Text { text, .. }] = message.content.as_slice() else {
        panic!("expected one assistant text block");
    };
    text
}

fn message_trace(message: &AssistantMessage) -> Value {
    let ApiKind::Custom(api) = &message.api else {
        panic!("expected the Faux custom API");
    };
    let usage = &message.usage;
    let cost = &usage.cost;
    json!({
        "text": message_text(message), "reason": message.stop_reason,
        "api": api.as_str(), "provider": message.provider, "model": message.model,
        "usage": [usage.input_tokens, usage.output_tokens, usage.cache_read_tokens,
                  usage.cache_write_tokens, usage.total_tokens.unwrap()],
        "cost": [cost.input_cost, cost.output_cost, cost.cache_read_cost,
                 cost.cache_write_cost, cost.total],
    })
}

fn event_trace(event: &AssistantStreamEvent) -> Value {
    match event {
        AssistantStreamEvent::Start { .. } => json!(["start"]),
        AssistantStreamEvent::TextStart { content_index, .. } => {
            json!(["text_start", content_index])
        }
        AssistantStreamEvent::TextDelta {
            content_index,
            delta,
            ..
        } => json!(["text_delta", content_index, delta]),
        AssistantStreamEvent::TextEnd {
            content_index,
            content,
            ..
        } => json!(["text_end", content_index, content]),
        AssistantStreamEvent::Done { reason, message } => {
            json!(["done", reason, message_trace(message)])
        }
        other => panic!("unexpected Faux Q05 event {other:?}"),
    }
}

fn timer_step_ns() -> u64 {
    let mut earlier = Instant::now();
    (0..4096)
        .filter_map(|_| {
            let later = Instant::now();
            let elapsed = later.duration_since(earlier).as_nanos().try_into().unwrap();
            earlier = later;
            (elapsed > 0).then_some(elapsed)
        })
        .min()
        .unwrap()
}

fn emit(value: Value) {
    let mut output = io::stdout().lock();
    writeln!(output, "FAUX_Q05 {value}").unwrap();
    output.flush().unwrap();
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "persistent observer for the Pi Faux Q05 performance harness"]
async fn observe_faux_q05() {
    let mut commands = io::stdin().lock().lines();
    let workload: Workload = serde_json::from_str(&commands.next().unwrap().unwrap()).unwrap();
    let consumer = Consumer::new(workload);
    emit(json!({
        "ready": true, "timer_step_ns": timer_step_ns(), "debug_assertions": cfg!(debug_assertions),
    }));
    let mut prepared = None;
    let mut finished = None;
    for command in commands {
        match serde_json::from_str(&command.unwrap()).unwrap() {
            Command::Prepare(batch) => {
                assert!(prepared.is_none() && finished.is_none());
                consumer.prepare(batch.requests);
                prepared = Some(batch);
                emit(json!({"prepared": true}));
            }
            Command::Run => {
                let (wall, samples, traces) = consumer.run(prepared.take().unwrap()).await;
                finished = Some((samples, traces));
                emit(json!({"wall_ns": wall}));
            }
            Command::Samples => {
                let (samples, traces) = finished.take().unwrap();
                emit(json!({"latencies_ns": samples, "traces": traces}));
            }
            Command::Finish => {
                assert!(prepared.is_none() && finished.is_none());
                emit(json!({"finished": true}));
                return;
            }
        }
    }
    panic!("Q05 controller exited before finish");
}
