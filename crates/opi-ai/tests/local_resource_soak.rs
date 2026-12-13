//! Runs the public minimal-core client and its registration/deferred probes.

#![cfg(target_os = "linux")]

#[path = "transport_soak/resources.rs"]
mod resources;

use std::cell::Cell;
use std::collections::HashSet;
use std::io::{self, BufRead};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex, Weak};

use futures_util::{StreamExt, stream};
use opi_ai::callbacks::RequestCallbacks;
use opi_ai::message::{AssistantContent, InputContent, Message, UserMessage};
use opi_ai::provider::{CacheRetention, ProviderError, ProviderErrorSummary, Request};
use opi_ai::stream::{AssistantStreamEvent, StopReason};
use opi_ai::test_support::faux::{
    FauxOptions, FauxProvider, FauxResponse, faux_assistant_message, faux_text,
};
use opi_ai::transcript::{Context, normalize_context};
use opi_ai::types::deferred::DeferredHandle;
use opi_ai::{ApiId, Models};
use opi_telemetry::backend::{ContextBackend, MetricsBackend, SpanBackend};
use opi_telemetry::{Attributes, ErrorStatus, SpanOptions, SpanStatus, TelemetryContext};
use resources::{checkpoint, emit};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Notify;

const CONTENT: &str = "abcdefghijklmnop";
const WAIT: u64 = 10;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Mode {
    Normal,
    Error,
    Cancel,
    Stop,
    Unread,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
enum Command {
    Sample {
        mode: Mode,
        count: usize,
        concurrency: usize,
        key_prefix: String,
        replay: bool,
    },
    Registrations {
        count: usize,
    },
    Deferred {
        count: usize,
        key_prefix: String,
    },
    Baseline,
    Finish,
}

#[derive(Debug, Default)]
struct Proof {
    callbacks: AtomicUsize,
    finished: AtomicUsize,
    done: Notify,
}

#[derive(Debug)]
struct Observer(Arc<Proof>);

impl ContextBackend for Observer {
    fn start_span(&self, _: &SpanOptions) -> opi_telemetry::Result<Arc<dyn SpanBackend>> {
        Ok(Arc::new(Self(self.0.clone())))
    }

    fn metrics(&self) -> Arc<dyn MetricsBackend> {
        TelemetryContext::noop().backend().metrics()
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl SpanBackend for Observer {
    fn set_attributes(&self, _: &Attributes) -> opi_telemetry::Result<()> {
        Ok(())
    }
    fn add_event(&self, _: &str, _: &Attributes) -> opi_telemetry::Result<()> {
        Ok(())
    }
    fn set_status(&self, _: SpanStatus) -> opi_telemetry::Result<()> {
        Ok(())
    }

    fn finish(&self, _: Option<ErrorStatus>) -> opi_telemetry::Result<()> {
        assert_eq!(self.0.finished.fetch_add(1, Relaxed), 0);
        self.0.done.notify_one();
        Ok(())
    }
}

fn faux(id: &str, pending_fetches: u64, paced: bool) -> FauxProvider {
    FauxProvider::new(FauxOptions {
        api: Some(ApiId::new(format!("faux:resource:{id}"))),
        provider: Some(id.into()),
        token_size: (Some(1), Some(1)),
        tokens_per_second: paced.then_some(1_000.0),
        pending_fetches,
        ..Default::default()
    })
}

fn request(provider: &FauxProvider, key: &str, proof: &Arc<Proof>) -> Request {
    let status = proof.clone();
    Request {
        model: format!("{}:{}", provider.provider_id(), provider.models()[0].id),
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
        extra_headers: Vec::new(),
        cache_retention: CacheRetention::Disabled,
        session_id: Some(key.into()),
        telemetry_context: Some(TelemetryContext::new(Arc::new(Observer(proof.clone())))),
        callbacks: RequestCallbacks::new().with_on_response(Arc::new(move |code, _| {
            assert_eq!(code, 200);
            assert_eq!(status.callbacks.fetch_add(1, Relaxed), 0);
            Ok(())
        })),
    }
}

fn text_input(request: &Request) -> &str {
    let [Message::User(user)] = request.context.messages() else {
        panic!("one user message")
    };
    let [InputContent::Text { text }] = user.content.as_slice() else {
        panic!("input text")
    };
    assert_eq!(request.session_id.as_deref(), Some(text.as_str()));
    assert_eq!(request.cache_retention, CacheRetention::Disabled);
    text
}

fn reply() -> opi_ai::message::AssistantMessage {
    faux_assistant_message([faux_text(CONTENT)])
}

fn text_event(
    event: AssistantStreamEvent,
    content: &mut String,
) -> (&'static str, Option<StopReason>) {
    let name = match event {
        AssistantStreamEvent::Start { .. } => "start",
        AssistantStreamEvent::TextStart {
            content_index: 0, ..
        } => "text_start",
        AssistantStreamEvent::TextDelta {
            content_index: 0,
            delta,
            ..
        } => {
            content.push_str(&delta);
            "text_delta"
        }
        AssistantStreamEvent::TextEnd {
            content_index: 0,
            content: text,
            ..
        } => {
            assert_eq!(&text, content);
            "text_end"
        }
        AssistantStreamEvent::Done { reason, .. } => return ("done", Some(reason)),
        other => panic!("unexpected Faux event {other:?}"),
    };
    (name, None)
}

async fn one(
    models: &Models,
    provider: &FauxProvider,
    mode: Mode,
    replay: bool,
    key: &str,
) -> (Value, Weak<Proof>) {
    let proof = Arc::new(Proof::default());
    let witness = Arc::downgrade(&proof);
    let input = request(provider, key, &proof);
    let cancel = input.cancel.clone();
    let mut call = models.stream_simple(provider.default_model(), input, Default::default());
    let mut trace = Vec::new();
    let mut content = String::new();
    let mut terminal = None;
    if mode != Mode::Unread {
        while let Some(item) = call.next().await {
            assert!(terminal.is_none());
            match item {
                Ok(event) => {
                    let (name, reason) = text_event(event, &mut content);
                    trace.push(name);
                    terminal = reason;
                    if name == "text_delta" {
                        if mode == Mode::Cancel {
                            cancel.cancel();
                        }
                        if mode == Mode::Stop {
                            break;
                        }
                    }
                }
                Err(error) => {
                    trace.push("error");
                    terminal = Some(error.message().stop_reason);
                    assert_eq!(
                        matches!(error.cause(), ProviderError::Cancelled),
                        mode == Mode::Cancel
                    );
                }
            }
        }
    }
    if matches!(mode, Mode::Stop | Mode::Unread) {
        // The public telemetry observer settles when the producer releases
        // its source, including with a fully unread consumer queue.
        proof.done.notified().await;
        if !replay {
            return (
                json!({"trace": trace, "delivered": "abandoned", "callbacks": proof.callbacks.load(Relaxed)}),
                witness,
            );
        }
        while let Some(item) = call.next().await {
            assert!(terminal.is_none());
            let (name, reason) = text_event(item.unwrap(), &mut content);
            trace.push(name);
            terminal = reason;
        }
    }
    let (message, delivered) = match call.result_after_cleanup().await {
        Ok(message) => (message, "message"),
        Err(failure) => (failure.into_parts().0, "typed-failure"),
    };
    match message.content.as_slice() {
        [] => assert!(content.is_empty()),
        [AssistantContent::Text { text, .. }] => assert_eq!(text, &content),
        other => panic!("unexpected result content {other:?}"),
    }
    assert_eq!(terminal, Some(message.stop_reason));
    assert_eq!(
        message.api,
        opi_ai::ApiKind::Custom(provider.api_id().clone())
    );
    assert_eq!(message.provider, provider.provider_id());
    (
        json!({"trace": trace, "text": content, "stop": message.stop_reason.as_str(), "delivered": delivered,
        "callbacks": proof.callbacks.load(Relaxed)}),
        witness,
    )
}

async fn sample(
    models: &Models,
    provider: &FauxProvider,
    mode: Mode,
    count: usize,
    concurrency: usize,
    key_prefix: &str,
    replay: bool,
) -> Value {
    let expected = Arc::new(Mutex::new(
        (0..count)
            .map(|index| format!("{key_prefix}/{index}"))
            .collect::<HashSet<_>>(),
    ));
    provider.set_responses((0..count).map(|_| {
        let expected = expected.clone();
        FauxResponse::factory(move |call| async move {
            assert!(expected.lock().unwrap().remove(text_input(&call.request)));
            if mode == Mode::Error {
                return Err(ProviderError::Config(ProviderErrorSummary::sanitized(
                    "controlled Faux failure",
                )));
            }
            Ok(reply())
        })
    }));
    let prior = provider.state().call_count;
    let active = &Cell::new(0);
    let peak = &Cell::new(0);
    let mut calls = stream::iter((0..count).map(|index| format!("{key_prefix}/{index}")))
        .map(|key| async move {
            active.set(active.get() + 1);
            peak.set(peak.get().max(active.get()));
            let result = one(models, provider, mode, replay, &key).await;
            active.set(active.get() - 1);
            result
        })
        .buffered(concurrency);
    let (first, witness) = calls.next().await.unwrap();
    let mut witnesses = vec![witness];
    while let Some((summary, witness)) = calls.next().await {
        assert_eq!(summary, first);
        witnesses.push(witness);
    }
    assert_eq!(provider.pending_response_count(), 0);
    assert_eq!(provider.state().call_count - prior, count);
    assert!(expected.lock().unwrap().is_empty());
    models.cleanup_session_resources(None).await.unwrap();
    json!({"count": count, "peak": peak.get(), "sample": first, "resources": checkpoint(&witnesses, WAIT).await})
}

fn registration_witness(provider: &FauxProvider) -> Weak<()> {
    let proof = Arc::new(());
    let weak = Arc::downgrade(&proof);
    provider.set_responses([FauxResponse::factory(move |_| async move {
        drop(proof);
        Ok(reply())
    })]);
    weak
}

async fn registrations(count: usize) -> Value {
    let mut models = Models::new();
    let shared = faux("shared", 0, false);
    let mut witnesses = vec![registration_witness(&shared)];
    for _ in 0..count {
        shared.register(&mut models).unwrap();
    }
    drop(shared);
    for index in 0..count {
        let id = format!("rotation-{index}");
        let provider = faux(&id, 0, false);
        witnesses.push(registration_witness(&provider));
        provider.register(&mut models).unwrap();
        assert!(models.delete_provider(&id));
    }
    assert_eq!(models.provider_ids(), vec!["shared"]);
    let while_registered = witnesses
        .iter()
        .filter(|ref_| ref_.strong_count() > 0)
        .count();
    models.clear_providers();
    models.cleanup_session_resources(None).await.unwrap();
    json!({"same": count, "unique": count, "while_registered": while_registered,
        "after": models.provider_ids(), "resources": checkpoint(&witnesses, WAIT).await})
}

async fn deferred(count: usize, prefix: &str) -> Value {
    let provider = faux("deferred", 1, false);
    let mut models = Models::new();
    provider.register(&mut models).unwrap();
    let executions = Arc::new(AtomicUsize::new(0));
    let mut handles = Vec::new();
    let mut witnesses = Vec::new();
    for index in 0..count {
        let key = format!("{prefix}/{index}");
        let input = Arc::new(Proof::default());
        witnesses.push(Arc::downgrade(&input));
        let step = if index % 4 == 0 {
            reply().into()
        } else {
            let key = key.clone();
            let count = executions.clone();
            FauxResponse::factory(move |call| async move {
                assert_eq!(text_input(&call.request), key);
                count.fetch_add(1, Relaxed);
                Ok(reply())
            })
        };
        provider.set_responses([step]);
        let submit = models
            .submit_deferred(provider.api_id(), request(&provider, &key, &input))
            .await
            .unwrap();
        assert_eq!(submit.stop_reason, StopReason::Deferred);
        assert_eq!(input.callbacks.load(Relaxed), 1);
        let handle = serde_json::to_string(submit.deferred.as_ref().unwrap()).unwrap();
        let restored: DeferredHandle = serde_json::from_str(&handle).unwrap();
        let pending = models
            .stream_deferred(&restored, Default::default())
            .result_after_cleanup()
            .await
            .unwrap();
        assert_eq!(pending.stop_reason, StopReason::Deferred);
        assert_eq!(pending.deferred.as_deref(), Some(&restored));
        match index % 4 {
            2 => {
                let ready = models
                    .stream_deferred(&restored, Default::default())
                    .result_after_cleanup()
                    .await
                    .unwrap();
                assert_eq!(ready.stop_reason, StopReason::Stop);
                assert_eq!(ready.content, vec![faux_text(CONTENT)]);
                assert_eq!(
                    models
                        .fetch_deferred(&restored, Default::default())
                        .await
                        .unwrap(),
                    ready
                );
            }
            3 => {
                models
                    .cancel_deferred(&restored, Default::default())
                    .await
                    .unwrap();
                assert!(
                    models
                        .stream_deferred(&restored, Default::default())
                        .result_after_cleanup()
                        .await
                        .is_err()
                );
            }
            _ => {}
        }
        handles.push(handle);
    }
    models
        .cleanup_session_resources(Some(&format!("{prefix}/0")))
        .await
        .unwrap();
    models.cleanup_session_resources(None).await.unwrap();
    let held = witnesses
        .iter()
        .map(|ref_| usize::from(ref_.strong_count() != 0))
        .collect::<Vec<_>>();
    let held_by_kind = (0..4)
        .map(|kind| held.iter().skip(kind).step_by(4).sum::<usize>())
        .collect::<Vec<_>>();
    drop(handles);
    models.clear_providers();
    drop(provider);
    json!({"count": count, "held": held_by_kind, "factory_runs": executions.load(Relaxed),
        "resources": checkpoint(&witnesses, WAIT).await})
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "run with the paired minimal-core S04/S05 driver"]
async fn observe_local_resource_soak() {
    let normal = faux("faux", 0, false);
    let cancel = faux("faux-cancel", 0, true);
    let mut models = Models::new();
    normal.register(&mut models).unwrap();
    cancel.register(&mut models).unwrap();
    emit(json!({"release": !cfg!(debug_assertions), "minimal": !cfg!(feature = "http-transport")}));
    for line in io::stdin().lock().lines() {
        match serde_json::from_str(&line.unwrap()).unwrap() {
            Command::Sample {
                mode,
                count,
                concurrency,
                key_prefix,
                replay,
            } => {
                let provider = if mode == Mode::Cancel {
                    &cancel
                } else {
                    &normal
                };
                emit(
                    sample(
                        &models,
                        provider,
                        mode,
                        count,
                        concurrency,
                        &key_prefix,
                        replay,
                    )
                    .await,
                );
            }
            Command::Registrations { count } => emit(registrations(count).await),
            Command::Deferred { count, key_prefix } => emit(deferred(count, &key_prefix).await),
            Command::Baseline => emit(checkpoint::<Proof>(&[], WAIT).await),
            Command::Finish => {
                emit(json!({"finished": true}));
                return;
            }
        }
    }
    panic!("driver exited before finish");
}
