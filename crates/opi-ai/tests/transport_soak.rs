//! Release observer for the public SDK's paired S04/S05 transport run.

#![cfg(all(target_os = "linux", feature = "provider-anthropic"))]

#[path = "transport_soak/resources.rs"]
mod resources;
#[cfg(feature = "protocol-adapters")]
#[path = "wire_q05/route.rs"]
mod route;

use std::cell::Cell;
use std::io::{self, BufRead};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex, Weak};

use futures_util::{StreamExt, stream};
use opi_ai::callbacks::RequestCallbacks;
use opi_ai::message::{AssistantContent, InputContent, Message, UserMessage};
use opi_ai::provider::{CacheRetention, ProviderError, Request, TransportPreference};
use opi_ai::stream::{AssistantStreamEvent, StopReason};
use opi_ai::transcript::{Context, normalize_context};
use opi_ai::{ChatModelRecord, Models, SimpleOptions};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Notify;

use resources::{checkpoint, checkpoint_with_pool, emit};

#[cfg(not(feature = "protocol-adapters"))]
mod route {
    use opi_ai::auth::{AuthScheme, StaticAuthResolver};
    use opi_ai::providers::anthropic::AnthropicProvider;
    use opi_ai::registry::ModelCapabilities;
    use opi_ai::{AuthProvenanceSource, ChatModelRecord, ModelInfo, Models, WireApi};
    use serde::Deserialize;
    use std::sync::Arc;

    #[derive(Deserialize)]
    pub(crate) struct Route {
        pub(crate) api: String,
        pub(crate) provider: String,
        pub(crate) model: String,
        pub(crate) base: String,
        pub(crate) key: String,
    }

    impl Route {
        pub(crate) fn register(&self) -> (Models, ChatModelRecord) {
            assert_eq!(self.api, "anthropic-messages");
            assert!(self.base.starts_with("http://127.0.0.1:"));
            let model = ModelInfo::new(
                &self.model,
                &self.model,
                WireApi::AnthropicMessages,
                ModelCapabilities::new(128_000, 4_096),
            );
            let mut models = Models::new();
            models
                .register_route(
                    Box::new(AnthropicProvider::for_route(
                        self.provider.clone(),
                        vec![model.clone()],
                        Some(self.base.clone()),
                        Default::default(),
                        Arc::default(),
                        false,
                    )),
                    Arc::new(StaticAuthResolver::new(
                        AuthScheme::ApiKey,
                        self.key.clone().into(),
                    )),
                    AuthProvenanceSource::Static,
                    Default::default(),
                )
                .unwrap();
            (models, ChatModelRecord::new(&self.provider, model))
        }
    }
}

#[derive(Deserialize)]
struct Fixture {
    route: route::Route,
    text_chunks: usize,
    max_tokens: u64,
    cleanup_deadline_seconds: u64,
    #[serde(default)]
    cancel_on_start: bool,
    transport: String,
    #[serde(default)]
    http2: bool,
    rust_result_provider: String,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Mode {
    Normal,
    Error,
    Cancel,
    Stop,
    Unread,
}

#[derive(Deserialize)]
struct Sample {
    mode: Mode,
    count: usize,
    concurrency: usize,
    key_prefix: String,
    replay: bool,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
enum Command {
    Configure(Fixture),
    Sample(Sample),
    Baseline,
    Release,
    Finish,
}

#[derive(Default)]
struct Witness {
    payload: AtomicUsize,
    response: Mutex<Vec<u16>>,
    raw: AtomicUsize,
    raw_text: AtomicUsize,
    last_raw: Notify,
    release: Notify,
}

fn text(key: &str, index: usize) -> String {
    format!("{key}/{index};")
}

fn has_text(value: &Value, expected: &str) -> bool {
    match value {
        Value::String(value) => value == expected,
        Value::Object(fields) => fields.values().any(|part| has_text(part, expected)),
        Value::Array(parts) => parts.iter().any(|part| has_text(part, expected)),
        _ => false,
    }
}

struct Consumer {
    fixture: Fixture,
    models: Models,
    record: ChatModelRecord,
}

impl Consumer {
    fn new(fixture: Fixture) -> Self {
        let (models, record) = fixture.route.register();
        Self {
            fixture,
            models,
            record,
        }
    }

    fn request(&self, key: &Arc<str>, mode: Mode, proof: &Arc<Witness>) -> Request {
        let body = proof.clone();
        let response = proof.clone();
        let raw = proof.clone();
        let raw_key = key.clone();
        let limit = self.fixture.text_chunks;
        let callbacks = RequestCallbacks::new()
            .with_on_payload(Arc::new(move |_| {
                body.payload.fetch_add(1, Relaxed);
                Ok(None)
            }))
            .with_on_response(Arc::new(move |status, _| {
                response.response.lock().unwrap().push(status);
                Ok(())
            }))
            .with_async_on_raw(move |value| {
                let proof = raw.clone();
                let key = raw_key.clone();
                async move {
                    proof.raw.fetch_add(1, Relaxed);
                    let index = proof.raw_text.load(Relaxed);
                    if index < limit && has_text(&value, &text(&key, index)) {
                        if index == 1 && mode == Mode::Stop {
                            proof.release.notified().await;
                        }
                        if proof.raw_text.fetch_add(1, Relaxed) + 1 == limit {
                            proof.last_raw.notify_one();
                        }
                    }
                    Ok(())
                }
            });
        Request {
            model: format!(
                "{}:{}",
                self.fixture.route.provider, self.fixture.route.model
            ),
            context: normalize_context(Context {
                messages: vec![Message::User(UserMessage {
                    content: vec![InputContent::Text {
                        text: key.to_string(),
                    }],
                    timestamp_ms: 0,
                })],
                ..Default::default()
            })
            .unwrap(),
            projection: Default::default(),
            transport: match self.fixture.transport.as_str() {
                "websocket" => TransportPreference::Websocket,
                "sse" => TransportPreference::Sse,
                "auto" => TransportPreference::Auto,
                other => panic!("unexpected transport {other}"),
            },
            max_tokens: None,
            temperature: None,
            sampling_params: None,
            thinking: Default::default(),
            stop_sequences: Vec::new(),
            metadata: None,
            cancel: Default::default(),
            timeout: None,
            extra_headers: vec![("x-opi-fixture-session".into(), key.to_string())],
            cache_retention: CacheRetention::Disabled,
            session_id: Some(key.to_string()),
            telemetry_context: None,
            callbacks,
        }
    }

    async fn consume(&self, sample: &Sample, index: usize) -> (Value, Weak<Witness>) {
        let key: Arc<str> = format!("{}/{index}", sample.key_prefix).into();
        let proof = Arc::new(Witness::default());
        let witness = Arc::downgrade(&proof);
        let mode = sample.mode;
        let request = self.request(&key, mode, &proof);
        let cancel = request.cancel.clone();
        let mut call = self.models.stream_simple(
            self.record.clone(),
            request,
            SimpleOptions {
                max_tokens: Some(self.fixture.max_tokens),
                ..Default::default()
            },
        );
        let mut trace = Vec::new();
        let mut chunks = Text::new(&key);
        if mode != Mode::Unread {
            loop {
                let event = call
                    .next()
                    .await
                    .expect("event reaching the release barrier")
                    .unwrap();
                trace.push(chunks.event(&event));
                if matches!(event, AssistantStreamEvent::TextDelta { .. })
                    || (mode == Mode::Cancel
                        && self.fixture.cancel_on_start
                        && matches!(event, AssistantStreamEvent::Start { .. }))
                {
                    break;
                }
            }
            if mode == Mode::Cancel {
                cancel.cancel();
            }
            if mode == Mode::Stop {
                proof.release.notify_one();
            }
        }
        if matches!(mode, Mode::Stop | Mode::Unread) {
            proof.last_raw.notified().await;
            tokio::task::yield_now().await;
            assert_eq!(proof.raw_text.load(Relaxed), self.fixture.text_chunks);
            if !sample.replay {
                return (
                    json!({"trace": trace, "delivered": "abandoned", "raw_text": proof.raw_text.load(Relaxed),
                    "payload": proof.payload.load(Relaxed)}),
                    witness,
                );
            }
        }
        let mut terminal = None;
        while let Some(event) = call.next().await {
            assert!(terminal.is_none(), "event following terminal");
            match event {
                Ok(event) => {
                    if let AssistantStreamEvent::Done { reason, .. } = &event {
                        terminal = Some(*reason);
                    }
                    trace.push(chunks.event(&event));
                }
                Err(failure) => {
                    let reason = failure.message().stop_reason;
                    terminal = Some(reason);
                    assert_eq!(
                        matches!(failure.cause(), ProviderError::Cancelled),
                        reason == StopReason::Aborted
                    );
                    trace.push(json!(["error", reason.as_str()]));
                }
            }
        }
        let (message, delivered) = match call.result_after_cleanup().await {
            Ok(message) => (message, "message"),
            Err(failure) => (failure.into_parts().0, "typed-failure"),
        };
        assert_eq!(terminal, Some(message.stop_reason));
        assert_eq!(message.model, self.fixture.route.model);
        assert_eq!(message.provider, self.fixture.rust_result_provider);
        assert_eq!(message.wire.unwrap().as_str(), self.fixture.route.api);
        let count = match mode {
            Mode::Cancel if self.fixture.cancel_on_start => 0,
            Mode::Error | Mode::Cancel => 1,
            _ => self.fixture.text_chunks,
        };
        assert_eq!(chunks.count, count);
        match message.content.as_slice() {
            [] if count == 0 => {}
            [AssistantContent::Text { text, .. }] if count != 0 => {
                assert_eq!(text, &chunks.content)
            }
            actual => panic!("unexpected content: {actual:?}"),
        }
        assert_eq!(
            message.error_message.is_some(),
            matches!(mode, Mode::Error | Mode::Cancel)
        );
        let usage = message.usage;
        (
            json!({"trace": trace, "delivered": delivered, "raw_text": proof.raw_text.load(Relaxed),
            "raw_count": proof.raw.load(Relaxed), "payload": proof.payload.load(Relaxed),
            "response": *proof.response.lock().unwrap(), "result_provider": message.provider,
            "usage": [json!(usage.input_tokens), json!(usage.output_tokens), json!(usage.cache_read_tokens),
                json!(usage.cache_write_tokens), json!(usage.total_tokens)], "raw_stop": message.raw_stop_reason}),
            witness,
        )
    }

    async fn sample(&self, sample: Sample) -> Value {
        let active = &Cell::new(0);
        let peak = &Cell::new(0);
        let sample = &sample;
        let mut calls = stream::iter(0..sample.count)
            .map(|index| async move {
                active.set(active.get() + 1);
                peak.set(peak.get().max(active.get()));
                let checked = self.consume(sample, index).await;
                active.set(active.get() - 1);
                checked
            })
            .buffered(sample.concurrency);
        let (first, witness) = calls.next().await.unwrap();
        let mut witnesses = vec![witness];
        while let Some((summary, weak)) = calls.next().await {
            assert_eq!(summary, first);
            witnesses.push(weak);
        }
        self.models.cleanup_session_resources(None).await.unwrap();
        let resources = self.checkpoint(&witnesses).await;
        json!({"count": sample.count, "peak": peak.get(), "sample": first, "resources": resources})
    }

    async fn checkpoint(&self, witnesses: &[Weak<Witness>]) -> Value {
        // Hyper owns one idle scan for the fixed HTTP/2 client. Dropping the
        // collection also drops the pool, which the Release command observes.
        checkpoint_with_pool(
            witnesses,
            self.fixture.cleanup_deadline_seconds,
            usize::from(self.fixture.http2),
        )
        .await
    }
}

struct Text<'a> {
    key: &'a str,
    content: String,
    count: usize,
}

impl<'a> Text<'a> {
    fn new(key: &'a str) -> Self {
        Self {
            key,
            content: String::new(),
            count: 0,
        }
    }

    fn event(&mut self, event: &AssistantStreamEvent) -> Value {
        match event {
            AssistantStreamEvent::Start { .. } => json!(["start"]),
            AssistantStreamEvent::TextStart {
                content_index: 0, ..
            } => json!(["text_start"]),
            AssistantStreamEvent::TextDelta {
                content_index: 0,
                delta,
                ..
            } => {
                assert_eq!(delta, &text(self.key, self.count));
                self.content.push_str(delta);
                self.count += 1;
                json!(["text_delta"])
            }
            AssistantStreamEvent::TextEnd {
                content_index: 0,
                content,
                ..
            } => {
                assert_eq!(content, &self.content);
                json!(["text_end"])
            }
            AssistantStreamEvent::Done { reason, .. } => json!(["done", reason.as_str()]),
            _ => panic!("unexpected text event {event:?}"),
        }
    }
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "run with the paired S04/S05 transport soak driver"]
async fn observe_transport_soak() {
    emit(json!({"release": !cfg!(debug_assertions), "full": cfg!(feature = "protocol-adapters")}));
    let mut consumer = None;
    for line in io::stdin().lock().lines() {
        match serde_json::from_str(&line.unwrap()).unwrap() {
            Command::Configure(fixture) => {
                consumer = Some(Consumer::new(fixture));
                emit(json!({"ready": true}));
            }
            Command::Sample(sample) => emit(consumer.as_ref().unwrap().sample(sample).await),
            Command::Baseline => emit(consumer.as_ref().unwrap().checkpoint(&[]).await),
            Command::Release => {
                let seconds = consumer.take().unwrap().fixture.cleanup_deadline_seconds;
                emit(checkpoint::<Witness>(&[], seconds).await);
            }
            Command::Finish => {
                emit(json!({"finished": true}));
                return;
            }
        }
    }
    panic!("driver exited without requesting finish");
}
