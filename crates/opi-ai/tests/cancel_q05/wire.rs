use std::io::ErrorKind;
use std::sync::atomic::Ordering;
use std::time::Instant;

use futures_util::StreamExt;
use opi_ai::auth::{AuthScheme, StaticAuthResolver};
use opi_ai::http::HttpClient;
use opi_ai::message::{InputContent, Message, UserMessage};
use opi_ai::providers::openai::OpenAiChatProvider;
use opi_ai::registry::ModelCapabilities;
use opi_ai::stream::AssistantStreamEvent;
use opi_ai::transcript::Context;
use opi_ai::{AuthProvenanceSource, ChatModelRecord, ModelInfo, Models, SimpleOptions, WireApi};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

use super::{Fixture, Sample, cancelled, traced_request};
use std::sync::Arc;

async fn exchange(listener: &TcpListener, fixture: &Fixture) -> (Instant, Value) {
    let (socket, _) = listener.accept().await.unwrap();
    socket.set_nodelay(true).unwrap();
    let mut socket = BufReader::new(socket);
    let mut line = String::new();
    socket.read_line(&mut line).await.unwrap();
    assert_eq!(line, "POST /v1/chat/completions HTTP/1.1\r\n");
    let mut length = None;
    let mut authorization = None;
    loop {
        line.clear();
        assert!(socket.read_line(&mut line).await.unwrap() > 0);
        if line == "\r\n" {
            break;
        }
        let (name, value) = line.split_once(':').unwrap();
        if name.eq_ignore_ascii_case("content-length") {
            length = Some(value.trim().parse().unwrap());
        } else if name.eq_ignore_ascii_case("authorization") {
            authorization = Some(value.trim().to_owned());
        }
    }
    let mut payload = vec![0; length.unwrap()];
    socket.read_exact(&mut payload).await.unwrap();
    let body: Value = serde_json::from_slice(&payload).unwrap();
    assert_eq!(
        authorization.as_deref(),
        Some(format!("Bearer {}", fixture.api_key).as_str())
    );
    assert_eq!(body["model"], "gpt-4o");
    assert_eq!(body["stream"], true);
    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
                Transfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
    let response = format!("{head}{:x}\r\n{}\r\n", fixture.sse.len(), fixture.sse);
    socket
        .get_mut()
        .write_all(response.as_bytes())
        .await
        .unwrap();
    // No terminating body chunk. This read only becomes ready when the SDK
    // closes its transport. Keep the listener and all client state alive.
    match socket.read(&mut [0]).await {
        Ok(0) => {}
        Err(error) if error.kind() == ErrorKind::ConnectionReset => {}
        result => panic!("expected client disconnect, got {result:?}"),
    }
    drop(socket);
    (
        Instant::now(),
        json!({
            "method": "POST", "path": "/v1/chat/completions", "authorization": authorization,
            "body": body,
        }),
    )
}

pub(super) async fn lane(fixture: &Fixture, count: usize, trace: bool) -> Vec<Sample> {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let info = ModelInfo::new(
        "gpt-4o",
        "Q05 OpenAI Chat",
        WireApi::OpenAiCompletions,
        ModelCapabilities::new(128_000, 4096),
    );
    let record = ChatModelRecord::new("openai", info.clone());
    let mut models = Models::new();
    let provider = OpenAiChatProvider::for_route(
        Some(base_url),
        "openai".into(),
        Default::default(),
        vec![info],
        Arc::new(HttpClient::new()),
    );
    models
        .register_route(
            Box::new(provider),
            Arc::new(StaticAuthResolver::new(
                AuthScheme::Bearer,
                fixture.api_key.clone().into(),
            )),
            AuthProvenanceSource::Static,
            Default::default(),
        )
        .unwrap();
    let mut samples = Vec::with_capacity(count);
    for _ in 0..count {
        let context = Context {
            messages: vec![Message::User(UserMessage {
                content: vec![InputContent::Text {
                    text: fixture.prompt.clone(),
                }],
                timestamp_ms: 0,
            })],
            ..Default::default()
        };
        let (request, status) = traced_request("openai:gpt-4o".into(), context);
        let cancel = request.cancel.clone();
        let client = async {
            let mut call = models.stream_simple(
                record.clone(),
                request,
                SimpleOptions {
                    max_tokens: Some(fixture.max_tokens),
                    ..Default::default()
                },
            );
            assert!(matches!(
                call.next().await.unwrap().unwrap(),
                AssistantStreamEvent::Start { .. }
            ));
            assert!(matches!(
                call.next().await.unwrap().unwrap(),
                AssistantStreamEvent::TextStart {
                    content_index: 0,
                    ..
                }
            ));
            let event = call.next().await.unwrap().unwrap();
            assert!(
                matches!(event, AssistantStreamEvent::TextDelta { content_index: 0, delta, .. } if delta == fixture.prefix)
            );
            assert_eq!(status.load(Ordering::Relaxed), 200);
            let events = vec![
                json!(["start"]),
                json!(["text_start", 0]),
                json!(["text_delta", 0, fixture.prefix]),
            ];
            let began = Instant::now();
            cancel.cancel();
            (began, cancelled(call, events, &fixture.prefix).await)
        };
        let ((freed, wire), (began, outcome)) = tokio::join!(exchange(&listener, fixture), client);
        samples.push(Sample::new(began, freed, outcome, wire, trace));
    }
    assert!(
        futures_util::poll!(Box::pin(listener.accept())).is_pending(),
        "unexpected second connection"
    );
    samples
}
