use super::{Agent, AgentError, AgentEvent, AgentMessage, Event, Message, StopReason};
use super::{mock_agent, parallel_notification, text_stream};

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use opi_ai::api::stream_proxy::{PiStreamProxy, PiStreamProxyOptions};
use opi_ai::http::HttpClient;
use opi_ai::test_support::MockProvider;
use opi_ai::{AuthProvenanceSource, AuthScheme, Models, StaticAuthResolver};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use opi_agent::tool::UpdateCallback;
use opi_agent::{Tool, ToolDef, ToolError, ToolResult};
use opi_ai::message::{AssistantContent, ToolCall};

async fn first_text() -> Duration {
    let mut agent = mock_agent(MockProvider::new(
        "mock",
        vec![text_stream(&"a".repeat(1000))],
    ));
    let first = Arc::new(Mutex::new(None));
    agent.subscribe(Box::new({
        let first = first.clone();
        move |event| {
            let at = Instant::now();
            if let AgentEvent::MessageUpdate {
                assistant_event, ..
            } = event
                && let Event::TextDelta { delta, .. } = assistant_event.as_ref()
            {
                assert_eq!(delta.len(), 1000);
                assert!(first.lock().unwrap().replace(at).is_none());
            }
        }
    }));
    let started = Instant::now();
    agent.prompt("hello").await.into_execution_result().unwrap();
    first.lock().unwrap().unwrap() - started
}

async fn listener_release_to_idle() -> Duration {
    let mut agent = mock_agent(MockProvider::new(
        "mock",
        vec![text_stream(&"a".repeat(1000))],
    ));
    let control = agent.control_handle();
    let entered = Arc::new(Notify::new());
    let released = Arc::new(Notify::new());
    let settled = Arc::new(AtomicBool::new(false));
    let second = Arc::new(AtomicBool::new(false));
    agent.subscribe_async({
        let entered = entered.clone();
        let released = released.clone();
        let settled = settled.clone();
        move |event, _| {
            let entered = entered.clone();
            let released = released.clone();
            let settled = settled.clone();
            async move {
                if matches!(event.as_ref(), AgentEvent::AgentEnd { .. }) {
                    entered.notify_one();
                    released.notified().await;
                    settled.store(true, Ordering::SeqCst);
                }
            }
        }
    });
    agent.subscribe(Box::new({
        let second = second.clone();
        move |event| {
            if matches!(event, AgentEvent::AgentEnd { .. }) {
                assert!(settled.load(Ordering::SeqCst));
                second.store(true, Ordering::SeqCst);
            }
        }
    }));
    let (idle, release) = tokio::join!(
        async {
            let outcome = agent.prompt("await test").await;
            let idle = Instant::now();
            outcome.into_execution_result().unwrap();
            assert!(!control.is_running() && second.load(Ordering::SeqCst));
            idle
        },
        async {
            entered.notified().await;
            assert!(control.is_running() && !second.load(Ordering::SeqCst));
            let release = Instant::now();
            released.notify_one();
            release
        }
    );
    idle - release
}

fn proxy_agent(listener: &TcpListener, client: Arc<HttpClient>) -> Agent {
    let proxy = PiStreamProxy::new(
        &format!("http://{}", listener.local_addr().unwrap()),
        json!({
            "id": "controlled-model", "name": "Controlled Model",
            "api": "openai-responses", "provider": "fixture",
            "baseUrl": "https://example.invalid/v1", "reasoning": false,
            "input": ["text"], "contextWindow": 8192, "maxTokens": 512,
            "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0}
        }),
        PiStreamProxyOptions::default(),
        client,
    )
    .unwrap();
    let spec = proxy.model_spec();
    let mut models = Models::new();
    models
        .register_route(
            Box::new(proxy),
            Arc::new(StaticAuthResolver::new(
                AuthScheme::Bearer,
                "fixture-token".into(),
            )),
            AuthProvenanceSource::Static,
            Default::default(),
        )
        .unwrap();
    Agent::for_model(Arc::new(models), spec).unwrap()
}

async fn peer_disconnect(listener: &TcpListener) -> Instant {
    const START: &str = "data: {\"type\":\"start\"}\n\n";
    let (socket, _) = listener.accept().await.unwrap();
    let mut reader = BufReader::new(socket);
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    assert_eq!(line, "POST /api/stream HTTP/1.1\r\n");
    let mut length = None;
    let mut authorized = false;
    loop {
        line.clear();
        assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
        let header = line.trim();
        if header.is_empty() {
            break;
        }
        if let Some(value) = header.strip_prefix("content-length: ") {
            length = Some(value.parse::<usize>().unwrap());
        }
        if header == "authorization: Bearer fixture-token" {
            authorized = true;
        }
    }
    let mut body = vec![0; length.expect("HTTP request content length")];
    reader.read_exact(&mut body).await.unwrap();
    assert!(authorized);
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:X}\r\n{START}\r\n",
        START.len()
    );
    reader
        .get_mut()
        .write_all(response.as_bytes())
        .await
        .unwrap();
    let disconnect = reader.read(&mut [0; 1]).await;
    let closed = Instant::now();
    match disconnect {
        Ok(0) => {}
        Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => {}
        other => panic!("expected peer disconnect from held-open response, got {other:?}"),
    }
    closed
}

async fn cancel_to_http_close(listener: &TcpListener, client: Arc<HttpClient>) -> Duration {
    let mut agent = proxy_agent(listener, client);
    let entered = Arc::new(Notify::new());
    let events = Arc::new(Mutex::new(Vec::new()));
    agent.subscribe(Box::new({
        let entered = entered.clone();
        let events = events.clone();
        move |event| {
            let phase = match event {
                AgentEvent::MessageStart {
                    message: AgentMessage::Llm(Message::Assistant(_)),
                } => {
                    entered.notify_one();
                    "assistant_start"
                }
                AgentEvent::MessageEnd {
                    message: AgentMessage::Llm(Message::Assistant(message)),
                } => {
                    assert_eq!(message.stop_reason, StopReason::Aborted);
                    "assistant_end"
                }
                AgentEvent::TurnEnd { .. } => "turn_end",
                AgentEvent::AgentEnd {
                    messages,
                    new_messages,
                } => {
                    assert_eq!(messages.len(), 1);
                    assert_eq!(new_messages.len(), 2);
                    "agent_end"
                }
                _ => return,
            };
            events.lock().unwrap().push(phase);
        }
    }));
    let control = agent.control_handle();
    let (result, requested, closed) = tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(
            agent.prompt("cancel"),
            async {
                entered.notified().await;
                let requested = Instant::now();
                control.abort();
                requested
            },
            peer_disconnect(listener),
        )
    })
    .await
    .expect("cancel must complete and the peer must disconnect");
    assert!(matches!(result.error(), Some(AgentError::Cancelled)));
    assert_eq!(
        *events.lock().unwrap(),
        ["assistant_start", "assistant_end", "turn_end", "agent_end"]
    );
    assert!(!control.is_running());
    closed - requested
}

struct CancellationProbeTool {
    started: Arc<AtomicUsize>,
    started_notify: Arc<Notify>,
}

impl Tool for CancellationProbeTool {
    fn definition(&self) -> ToolDef {
        ToolDef {
            name: "cancel_probe".into(),
            description: "waits for cancellation".into(),
            input_schema: json!({"type": "object"}),
            constrained_sampling: None,
        }
    }

    fn execute(
        &self,
        _call_id: &str,
        _args: Value,
        cancel: CancellationToken,
        _update: Option<UpdateCallback>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<ToolResult, ToolError>> + Send>>
    {
        let started = self.started.clone();
        let started_notify = self.started_notify.clone();
        Box::pin(async move {
            started.fetch_add(1, Ordering::SeqCst);
            started_notify.notify_one();
            cancel.cancelled().await;
            Err(ToolError::Cancelled)
        })
    }
}

#[tokio::test]
#[ignore = "explicit paired Agent cancellation measurement"]
async fn observe_parallel_cancel() {
    let calls = std::env::var("OPI_PARALLEL_CANCEL_CALLS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(32);
    assert!(calls > 0);
    let tool_started = Arc::new(AtomicUsize::new(0));
    let started_notify = Arc::new(Notify::new());
    let tool = CancellationProbeTool {
        started: tool_started.clone(),
        started_notify: started_notify.clone(),
    };
    let tool_calls = (0..calls)
        .map(|index| AssistantContent::ToolCall {
            tool_call: ToolCall {
                id: format!("cancel-{index}"),
                name: "cancel_probe".into(),
                arguments: "{}".into(),
                namespace: None,
                signature: None,
                arguments_error: None,
            },
        })
        .collect();
    let provider = MockProvider::new("mock", vec![super::blocks_response(tool_calls)]);
    let mut agent = super::mock_agent(provider);
    agent
        .set_tools(
            super::common::registrations_from(vec![Box::new(tool)]),
            super::common::permissive_authorizer(),
        )
        .unwrap();
    let ended = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let sequence = Arc::new(Mutex::new(Vec::<String>::new()));
    agent.subscribe(Box::new({
        let ended = ended.clone();
        let sequence = sequence.clone();
        move |event| match event {
            AgentEvent::ToolExecutionStart { tool_call_id, .. } => {
                sequence
                    .lock()
                    .unwrap()
                    .push(format!("start:{tool_call_id}"));
            }
            AgentEvent::ToolExecutionEnd { tool_call_id, .. } => {
                ended.fetch_add(1, Ordering::SeqCst);
                sequence.lock().unwrap().push(format!("end:{tool_call_id}"));
            }
            AgentEvent::AgentEnd { .. } => {
                sequence.lock().unwrap().push("agent_end".into());
            }
            _ => {}
        }
    }));
    let control = agent.control_handle();
    let run = tokio::spawn(async move { agent.prompt("cancel").await });
    tokio::time::timeout(Duration::from_secs(2), async {
        while tool_started.load(Ordering::SeqCst) < calls {
            started_notify.notified().await;
        }
    })
    .await
    .expect("parallel cancellation tool must start");
    let requested = Instant::now();
    control.abort();
    let outcome = tokio::time::timeout(Duration::from_secs(2), run)
        .await
        .expect("parallel cancellation must settle")
        .expect("parallel cancellation task must join");
    let settled = requested.elapsed();
    let event_order = sequence.lock().unwrap().clone();
    let agent_end = event_order
        .iter()
        .position(|event| event == "agent_end")
        .expect("parallel cancellation must emit AgentEnd");
    assert_eq!(
        event_order
            .iter()
            .filter(|event| event.starts_with("start:"))
            .count(),
        calls
    );
    assert_eq!(
        event_order
            .iter()
            .filter(|event| event.starts_with("end:"))
            .count(),
        calls
    );
    assert_eq!(event_order[agent_end + 1..].len(), 0);
    let mut starts = BTreeMap::new();
    let mut ends = BTreeMap::new();
    for (index, event) in event_order.iter().enumerate() {
        if let Some(call_id) = event.strip_prefix("start:") {
            assert!(starts.insert(call_id.to_owned(), index).is_none());
        } else if let Some(call_id) = event.strip_prefix("end:") {
            assert!(ends.insert(call_id.to_owned(), index).is_none());
        }
    }
    assert_eq!(starts.len(), calls);
    assert_eq!(ends.len(), calls);
    for (call_id, start) in starts {
        assert!(start < ends[&call_id]);
        assert!(ends[&call_id] < agent_end);
    }
    println!(
        "AGENT_PARALLEL_CANCEL {}",
        json!({
            "calls": calls,
            "started": tool_started.load(Ordering::SeqCst),
            "ended": ended.load(Ordering::SeqCst),
            "cancelled": matches!(outcome.error(), Some(opi_agent::AgentError::Cancelled)),
            "event_order_valid": true,
            "event_count": event_order.len(),
            "cancel_to_settled_ms": settled.as_secs_f64() * 1000.0,
        })
    );
    assert!(matches!(
        outcome.error(),
        Some(opi_agent::AgentError::Cancelled)
    ));
    assert_eq!(ended.load(Ordering::SeqCst), calls);
}

#[tokio::test]
async fn proxy_abort_observes_disconnect_and_settles_the_run() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    cancel_to_http_close(&listener, Arc::new(HttpClient::new())).await;
}

// Run explicitly in release mode with the frozen Windows budget.
#[tokio::test]
#[ignore = "requires explicit release-mode scoring on the calibrated host"]
async fn score_frozen_agent_performance_budget() {
    let budget_path = std::env::var_os("OPI_AGENT_PERF_BUDGET").expect("frozen budget path");
    let budget: Value = serde_json::from_slice(&std::fs::read(budget_path).unwrap()).unwrap();
    let scope = &budget["scoring"];
    let warmups = scope["warmupsPerCasePerProcess"].as_u64().unwrap();
    let rounds = scope["samplesPerCasePerProcess"].as_u64().unwrap();
    assert_eq!((warmups, rounds), (5, 50));
    let mut measurements = BTreeMap::<&str, Vec<f64>>::new();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = Arc::new(HttpClient::new());
    for round in 0..warmups + rounds {
        for (key, elapsed) in [
            ("first_text", first_text().await),
            ("tool_b_to_listener", parallel_notification(false).await),
            ("listener_release_to_idle", listener_release_to_idle().await),
            (
                "cancel_to_http_close",
                cancel_to_http_close(&listener, client.clone()).await,
            ),
        ] {
            if round >= warmups {
                measurements
                    .entry(key)
                    .or_default()
                    .push(elapsed.as_secs_f64() * 1000.0);
            }
        }
    }
    let mut pass = true;
    let mut report = BTreeMap::new();
    for (key, samples) in measurements {
        let mut sorted = samples.clone();
        sorted.sort_by(f64::total_cmp);
        let quantile = |percent: usize| sorted[(percent * sorted.len()).div_ceil(100) - 1];
        let p95 = quantile(95);
        let limit = budget["cases"][key]["maxP95Ms"].as_f64().unwrap();
        pass &= p95 <= limit;
        report.insert(key, json!({
            "p50Ms": quantile(50), "p95Ms": p95, "p99Ms": quantile(99), "maxP95Ms": limit, "samplesMs": samples,
        }));
    }
    println!(
        "agent_performance {}",
        json!({"pass": pass, "results": report})
    );
    assert!(pass, "at least one p95 exceeded its frozen budget");
}
