//! Isolated public SDK consumer for the paired S04/S05 run.

#![cfg(target_os = "linux")]

#[path = "resource_soak/events.rs"]
mod events;

use std::cell::Cell;
use std::io::{self, BufRead, Write};
use std::sync::atomic::{AtomicU16, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use futures_util::{StreamExt, stream};
use opi_ai::auth::{AuthScheme, StaticAuthResolver};
use opi_ai::callbacks::RequestCallbacks;
use opi_ai::http::HttpClient;
use opi_ai::message::{InputContent, Message, UserMessage};
use opi_ai::provider::{CacheRetention, Request};
use opi_ai::providers::openai::OpenAiChatProvider;
use opi_ai::registry::ModelCapabilities;
use opi_ai::transcript::{Context, normalize_context};
use opi_ai::{AuthProvenanceSource, ChatModelRecord, ModelInfo, Models, SimpleOptions, WireApi};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Notify;

#[derive(Deserialize)]
struct Fixture {
    origin: String,
    synthetic_key: String,
    text_chunks: usize,
    max_tokens: u64,
    cleanup_deadline_seconds: u64,
}

#[derive(Deserialize)]
struct Sample {
    mode: Mode,
    count: usize,
    concurrency: usize,
    key_prefix: String,
    replay: bool,
    #[serde(default)]
    args: String,
    #[serde(default)]
    slice_chars: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Mode {
    Normal,
    Error,
    Cancel,
    Stop,
    Unread,
    Long,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
enum Command {
    Configure(Fixture),
    Sample(Sample),
    Baseline,
    Finish,
}

#[derive(Default)]
struct CallWitness {
    status: AtomicU16,
    raw: AtomicUsize,
    payload: AtomicUsize,
    raw_done: Notify,
    release: Notify,
}

struct Consumer {
    fixture: Fixture,
    models: Models,
    record: ChatModelRecord,
}

impl Consumer {
    fn new(fixture: Fixture) -> Self {
        assert!(fixture.origin.starts_with("http://127.0.0.1:"));
        let info = ModelInfo::new(
            "gpt-4o",
            "S04/S05 OpenAI Chat",
            WireApi::OpenAiCompletions,
            ModelCapabilities::new(128_000, 4096),
        );
        let record = ChatModelRecord::new("openai", info.clone());
        let provider = OpenAiChatProvider::for_route(
            Some(fixture.origin.clone()),
            "openai".into(),
            Default::default(),
            vec![info],
            Arc::new(HttpClient::new()),
        );
        let mut models = Models::new();
        models
            .register_route(
                Box::new(provider),
                Arc::new(StaticAuthResolver::new(
                    AuthScheme::Bearer,
                    fixture.synthetic_key.clone().into(),
                )),
                AuthProvenanceSource::Static,
                Default::default(),
            )
            .unwrap();
        Self {
            fixture,
            models,
            record,
        }
    }

    fn request(&self, key: &str, mode: Mode, proof: &Arc<CallWitness>) -> Request {
        let body_proof = proof.clone();
        let status_proof = proof.clone();
        let raw_proof = proof.clone();
        let text_chunks = self.fixture.text_chunks;
        let raw_key: Arc<str> = key.into();
        let callbacks = RequestCallbacks::new()
            .with_on_payload(Arc::new(move |_| {
                assert_eq!(body_proof.payload.fetch_add(1, Relaxed), 0);
                Ok(None)
            }))
            .with_on_response(Arc::new(move |code, _| {
                assert_eq!(status_proof.payload.load(Relaxed), 1);
                assert_eq!(status_proof.status.swap(code, Relaxed), 0);
                Ok(())
            }))
            .with_async_on_raw(move |value| {
                let proof = raw_proof.clone();
                let key = raw_key.clone();
                async move {
                    assert_eq!(proof.status.load(Relaxed), 200);
                    let index = proof.raw.fetch_add(1, Relaxed);
                    let choice = &value["choices"][0];
                    if mode == Mode::Long {
                        assert_eq!(value["id"], "chat_1");
                        return Ok(());
                    }
                    assert_eq!(value["id"], *key);
                    if mode == Mode::Stop && index == 1 {
                        proof.release.notified().await;
                    }
                    if index < text_chunks {
                        assert_eq!(choice["delta"]["content"], events::text(&key, index));
                    } else {
                        assert_eq!(index, text_chunks);
                        assert_eq!(choice["finish_reason"], "stop");
                        proof.raw_done.notify_one();
                    }
                    Ok(())
                }
            });
        Request {
            model: "openai:gpt-4o".into(),
            context: normalize_context(Context {
                messages: vec![Message::User(UserMessage {
                    content: vec![InputContent::Text { text: key.into() }],
                    timestamp_ms: 0,
                })],
                ..Default::default()
            })
            .unwrap(),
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
            extra_headers: vec![("x-opi-fixture-session".into(), key.into())],
            cache_retention: CacheRetention::Disabled,
            session_id: Some(key.into()),
            telemetry_context: None,
            callbacks,
        }
    }

    async fn consume(&self, sample: &Sample, index: usize) -> (Value, Weak<CallWitness>) {
        let key = format!("{}/{index}", sample.key_prefix);
        let mode = sample.mode;
        let proof = Arc::new(CallWitness::default());
        let witness = Arc::downgrade(&proof);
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
        assert!(witness.strong_count() >= 2, "live request callback graph");
        let chunks = self.fixture.text_chunks;
        if !matches!(mode, Mode::Error | Mode::Unread | Mode::Long) {
            events::read_prefix(&mut call, &key).await;
            if mode == Mode::Cancel {
                cancel.cancel();
            }
            if mode == Mode::Stop {
                proof.release.notify_one();
            }
        }
        if matches!(mode, Mode::Stop | Mode::Unread) {
            proof.raw_done.notified().await;
            tokio::task::yield_now().await;
            assert_eq!(proof.raw.load(Relaxed), chunks + 1);
            assert_eq!(proof.status.load(Relaxed), 200);
            if !sample.replay {
                return (
                    json!({"status": 200, "raw": chunks + 1, "delivery": "abandoned"}),
                    witness,
                );
            }
            if mode == Mode::Unread {
                events::read_prefix(&mut call, &key).await;
            }
        }
        let result = events::finish(call, sample, &key, chunks, &proof).await;
        (result, witness)
    }

    async fn sample(&self, sample: Sample) -> Value {
        let count = sample.count;
        let active = &Cell::new(0);
        let peak = &Cell::new(0);
        let sample = &sample;
        let mut calls = stream::iter(0..count)
            .map(|i| async move {
                active.set(active.get() + 1);
                peak.set(peak.get().max(active.get()));
                let outcome = self.consume(sample, i).await;
                active.set(active.get() - 1);
                outcome
            })
            .buffered(sample.concurrency);
        let (first, weak) = calls.next().await.unwrap();
        let mut witnesses = vec![weak];
        while let Some((summary, weak)) = calls.next().await {
            assert_eq!(first, summary);
            witnesses.push(weak);
        }
        assert_eq!(witnesses.len(), count);
        assert_eq!(active.get(), 0);
        json!({"count": count, "peak": peak.get(), "sample": first, "witnesses": {"request_callbacks": count},
            "resources": checkpoint(&witnesses, self.fixture.cleanup_deadline_seconds).await})
    }
}

async fn checkpoint(witnesses: &[Weak<CallWitness>], seconds: u64) -> Value {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    loop {
        tokio::task::yield_now().await;
        let descriptors: Vec<_> = std::fs::read_dir("/proc/self/fd")
            .unwrap()
            .filter_map(|entry| std::fs::read_link(entry.unwrap().path()).ok())
            .collect();
        // read_dir itself owns an FD while iterating. Exclude that handle.
        let fd = descriptors.len() - 1;
        let sockets = descriptors
            .iter()
            .filter(|path| path.to_string_lossy().starts_with("socket:"))
            .count();
        let tcp_sockets = ["/proc/net/tcp", "/proc/net/tcp6"]
            .into_iter()
            .map(|path| std::fs::read_to_string(path).unwrap())
            .flat_map(|table| {
                table
                    .lines()
                    .skip(1)
                    .filter_map(|line| {
                        line.split_whitespace()
                            .nth(9)
                            .map(|inode| format!("socket:[{inode}]"))
                    })
                    .collect::<Vec<_>>()
            })
            .filter(|socket| {
                descriptors
                    .iter()
                    .any(|path| path.as_os_str() == socket.as_str())
            })
            .count();
        let live = witnesses
            .iter()
            .filter(|weak| weak.strong_count() != 0)
            .count();
        let tasks = tokio::runtime::Handle::current()
            .metrics()
            .num_alive_tasks();
        if (tasks == 0 && tcp_sockets == 0 && live == 0) || Instant::now() >= deadline {
            let status = std::fs::read_to_string("/proc/self/status").unwrap();
            let rss = status
                .lines()
                .find_map(|line| line.strip_prefix("VmRSS:"))
                .unwrap()
                .split_whitespace()
                .next()
                .unwrap()
                .parse::<usize>()
                .unwrap()
                * 1024;
            return json!({"fd": fd, "sockets": sockets, "tcp_sockets": tcp_sockets, "live": if live == 0 { json!({}) } else { json!({"request_callbacks": live}) },
                "tasks": tasks, "rss": rss});
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn emit(value: Value) {
    let mut output = io::stdout().lock();
    writeln!(output, "SOAK {value}").unwrap();
    output.flush().unwrap();
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "run with the paired S04/S05 resource-soak driver"]
async fn observe_resource_soak() {
    emit(json!({"release": !cfg!(debug_assertions)}));
    let mut consumer = None;
    for line in io::stdin().lock().lines() {
        match serde_json::from_str(&line.unwrap()).unwrap() {
            Command::Configure(fixture) => {
                consumer = Some(Consumer::new(fixture));
                emit(json!({"ready": true}));
            }
            Command::Sample(sample) => emit(consumer.as_ref().unwrap().sample(sample).await),
            Command::Baseline => emit(
                checkpoint(
                    &[],
                    consumer.as_ref().unwrap().fixture.cleanup_deadline_seconds,
                )
                .await,
            ),
            Command::Finish => {
                emit(json!({"finished": true}));
                return;
            }
        }
    }
    panic!("driver exited without requesting finish");
}
