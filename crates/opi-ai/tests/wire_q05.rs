//! Public Models consumer for the Pi 1.6.1 paired chat wire replay.

use std::io::{self, BufRead, Write};
use std::time::Instant;

use futures_util::{StreamExt, future::join_all};
use opi_ai::message::{
    AssistantContent, AssistantMessage, InputContent, Message, ToolCall, ToolDef, UserMessage,
};
use opi_ai::provider::{CacheRetention, ProviderError, Request, TransportPreference};
use opi_ai::stream::{AssistantStreamEvent, StopReason};
use opi_ai::transcript::{Context, normalize_context};
use opi_ai::{ChatModelRecord, Models, SimpleOptions};
use serde::Deserialize;
use serde_json::{Value, json};

#[path = "wire_q05/route.rs"]
mod route;

#[derive(Deserialize)]
struct Fixture {
    route: route::Route,
    prompt: String,
    text: String,
    first_chunk: String,
    max_tokens: u64,
    transport: String,
    cancel_on_start: bool,
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Workload {
    Text,
    Tools,
    Error,
    Cancel,
}

#[derive(Deserialize)]
struct Batch {
    workload: Workload,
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

fn request(fixture: &Fixture, workload: Workload) -> Request {
    let context = Context {
        messages: vec![Message::User(UserMessage {
            content: vec![InputContent::Text {
                text: fixture.prompt.clone(),
            }],
            timestamp_ms: 0,
        })],
        tools: if workload == Workload::Tools {
            vec![ToolDef {
                name: "lookup".into(),
                description: "Look up a value".into(),
                input_schema: json!({
                    "type": "object", "properties": { "value": { "type": "integer" } },
                    "required": ["value"],
                }),
                constrained_sampling: None,
            }]
        } else {
            Vec::new()
        },
        ..Default::default()
    };
    Request {
        model: format!("{}:{}", fixture.route.provider, fixture.route.model),
        context: normalize_context(context).unwrap(),
        projection: Default::default(),
        transport: if fixture.transport == "websocket" {
            TransportPreference::Websocket
        } else {
            TransportPreference::Sse
        },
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
        callbacks: Default::default(),
    }
}

fn tool_fields(tool_call: &ToolCall) -> Value {
    assert!(tool_call.arguments_error.is_none());
    let arguments: Value = serde_json::from_str(&tool_call.arguments).unwrap();
    json!([tool_call.id, tool_call.name, arguments])
}

fn observed_event(event: &AssistantStreamEvent, trace: bool) -> (u32, Value) {
    macro_rules! event {
        ($kind:literal, $name:literal $(, $field:expr)*) => {
            ($kind, if trace { json!([$name $(, $field)*]) } else { Value::Null })
        }
    }
    use AssistantStreamEvent::*;
    match event {
        Start { .. } => event!(1, "start"),
        TextStart { content_index, .. } => event!(2, "text_start", content_index),
        TextDelta {
            content_index,
            delta,
            ..
        } => event!(3, "text_delta", content_index, delta),
        TextEnd {
            content_index,
            content,
            ..
        } => event!(4, "text_end", content_index, content),
        ToolCallStart { content_index, .. } => event!(5, "tool_call_start", content_index),
        ToolCallDelta {
            content_index,
            delta,
            ..
        } => event!(6, "tool_call_delta", content_index, delta),
        ToolCallEnd {
            content_index,
            tool_call,
            ..
        } => event!(7, "tool_call_end", content_index, tool_fields(tool_call)),
        Done { reason, .. } => event!(8, "done", reason.as_str()),
        event => panic!("unexpected Q05 event {event:?}"),
    }
}

fn message_trace(message: &AssistantMessage) -> Value {
    let content = message
        .content
        .iter()
        .map(|entry| match entry {
            AssistantContent::Text { text, .. } => json!(["text", text]),
            AssistantContent::ToolCall { tool_call } => {
                json!(["tool_call", tool_fields(tool_call)])
            }
            other => panic!("unexpected Q05 content {other:?}"),
        })
        .collect::<Vec<_>>();
    let usage = &message.usage;
    json!({
        "api": message.wire.map(|api| api.as_str()), "provider": message.provider, "model": message.model,
        "stop": message.stop_reason.as_str(), "raw_stop": message.raw_stop_reason,
        "response_id": message.response_id, "content": content, "error": message.error_message,
        "usage": [usage.input_tokens, usage.output_tokens, usage.cache_read_tokens, usage.cache_write_tokens,
                  usage.total_tokens],
        "cost": [usage.cost.input_cost, usage.cost.output_cost, usage.cost.cache_read_cost,
                 usage.cost.cache_write_cost, usage.cost.total],
    })
}

fn check_result(message: &AssistantMessage, fixture: &Fixture, workload: Workload) {
    let expected = match workload {
        Workload::Text => StopReason::Stop,
        Workload::Tools => StopReason::ToolUse,
        Workload::Error => StopReason::Error,
        Workload::Cancel => StopReason::Aborted,
    };
    assert_eq!(message.stop_reason, expected, "{message:?}");
    if workload == Workload::Tools {
        assert_eq!(message.content.len(), 4, "{message:?}");
        return;
    }
    let expected_text = match workload {
        Workload::Text => Some(fixture.text.as_str()),
        Workload::Cancel if fixture.cancel_on_start => None,
        _ => Some(fixture.first_chunk.as_str()),
    };
    match message.content.as_slice() {
        [AssistantContent::Text { text, .. }] if Some(text.as_str()) == expected_text => {}
        [] if expected_text.is_none() => {}
        other => panic!("Q05 {expected:?} expected {expected_text:?}, got {other:?} / {message:?}"),
    }
}

struct Sample {
    latency_ns: u64,
    signature: u32,
    trace: Option<Value>,
}

async fn observe(
    models: &Models,
    record: &ChatModelRecord,
    fixture: &Fixture,
    batch: &Batch,
) -> Sample {
    let began = Instant::now();
    let request = request(fixture, batch.workload);
    let cancel = request.cancel.clone();
    let mut call = models.stream_simple(
        record.clone(),
        request,
        SimpleOptions {
            max_tokens: Some(fixture.max_tokens),
            ..Default::default()
        },
    );
    let mut signature = 0_u32;
    let mut events = Vec::new();
    let mut error = None;
    let mut terminal = None;
    while let Some(event) = call.next().await {
        assert!(terminal.is_none(), "event following terminal");
        let (kind, observation) = match event {
            Ok(event) => {
                if let AssistantStreamEvent::Done { reason, .. } = &event {
                    terminal = Some(*reason);
                }
                observed_event(&event, batch.trace)
            }
            Err(failure) => {
                let reason = failure.message().stop_reason;
                terminal = Some(reason);
                assert_eq!(
                    matches!(failure.cause(), ProviderError::Cancelled),
                    reason == StopReason::Aborted
                );
                error = batch.trace.then(|| failure.cause().to_string());
                (
                    9,
                    if batch.trace {
                        json!(["error", reason.as_str()])
                    } else {
                        Value::Null
                    },
                )
            }
        };
        signature = signature.wrapping_mul(31).wrapping_add(kind);
        if batch.trace {
            events.push(observation);
        }
        let cancel_event = if fixture.cancel_on_start { 1 } else { 3 };
        if batch.workload == Workload::Cancel && kind == cancel_event {
            cancel.cancel();
        }
    }
    let (message, delivery) = match call.result().await {
        Ok(message) => (message, "message"),
        Err(failure) => (failure.into_parts().0, "typed-failure"),
    };
    assert_eq!(terminal, Some(message.stop_reason));
    if !batch.trace {
        check_result(&message, fixture, batch.workload);
    }
    let latency_ns = began.elapsed().as_nanos().try_into().unwrap();
    let trace = batch.trace.then(|| {
        json!({
            "events": events, "result": message_trace(&message), "delivery": delivery,
            "eof": true, "cause": error,
        })
    });
    Sample {
        latency_ns,
        signature,
        trace,
    }
}

async fn run(
    models: &Models,
    record: &ChatModelRecord,
    fixture: &Fixture,
    batch: &Batch,
) -> Vec<Sample> {
    assert_eq!(batch.requests % batch.concurrency, 0);
    join_all((0..batch.concurrency).map(|_| async {
        let count = batch.requests / batch.concurrency;
        let mut samples = Vec::with_capacity(count);
        for _ in 0..count {
            samples.push(observe(models, record, fixture, batch).await);
        }
        samples
    }))
    .await
    .into_iter()
    .flatten()
    .collect()
}

fn emit(value: Value) {
    let mut out = io::stdout().lock();
    writeln!(out, "WIRE_Q05 {value}").unwrap();
    out.flush().unwrap();
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires the paired Q05 controller and local peer"]
async fn observe_wire_q05() {
    let (input, mut commands) = tokio::sync::mpsc::channel(1);
    let reader = std::thread::spawn(move || {
        for line in io::stdin().lock().lines() {
            if input.blocking_send(line.unwrap()).is_err() {
                break;
            }
        }
    });
    let fixture: Fixture = serde_json::from_str(&commands.recv().await.unwrap()).unwrap();
    let (models, record) = fixture.route.register();
    let mut batch = None;
    let mut samples = None;
    emit(json!({"ready": true}));
    while let Some(line) = commands.recv().await {
        match serde_json::from_str(&line).unwrap() {
            Command::Prepare(next) => {
                assert!(batch.replace(next).is_none() && samples.is_none());
                emit(json!({"prepared": true}));
            }
            Command::Run => {
                let next = batch.take().expect("prepare the batch before running it");
                let start = Instant::now();
                let result = run(&models, &record, &fixture, &next).await;
                let wall = start.elapsed().as_nanos();
                samples = Some(result);
                emit(json!({"wall_ns": wall}));
            }
            Command::Samples => {
                let samples = samples
                    .take()
                    .expect("run the batch before reading samples");
                emit(json!({
                    "latencies_ns": samples.iter().map(|s| s.latency_ns).collect::<Vec<_>>(),
                    "signatures": samples.iter().map(|s| s.signature).collect::<Vec<_>>(),
                    "traces": samples.into_iter().filter_map(|s| s.trace).collect::<Vec<_>>(),
                }));
            }
            Command::Finish => {
                emit(json!({"finished": true}));
                reader.join().unwrap();
                return;
            }
        }
    }
    panic!("Q05 controller disconnected");
}
