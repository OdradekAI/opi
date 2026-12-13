//! Full-call cumulative allocation probe for Pi's long tool-argument fixture.

use std::io::{self, BufRead, Write};
use std::time::Instant;

use allocator::{AllocationCounter, AllocationWindow};
use futures_util::StreamExt;
use opi_ai::constrained_sampling::ConstrainedSampling;
use opi_ai::message::{
    AssistantContent, AssistantMessage, InputContent, Message, ToolCall, ToolDef, UserMessage,
    parse_streaming_json,
};
use opi_ai::model_info::{
    ModelInfo, OpenAiCodexResponsesCompat, OpenAiResponsesCompat, OpenAiResponsesSourceCompat,
    WireCompat,
};
use opi_ai::provider::{CacheRetention, Request, TransportPreference};
use opi_ai::stream::{AssistantStreamEvent, StopReason};
use opi_ai::streaming_json::{JsonChange, JsonPathSegment, StreamingJsonParser};
use opi_ai::test_support::faux::{
    FauxOptions, FauxProvider, faux_assistant_message, faux_tool_call,
};
use opi_ai::transcript::{Context, normalize_context};
use opi_ai::{ApiId, ChatModelRecord, Models, SimpleOptions, WireApi, registry::ModelCapabilities};
use serde::Deserialize;
use serde_json::{Value, json};

#[path = "tool_arguments_q05/allocator.rs"]
mod allocator;
#[path = "wire_q05/route.rs"]
mod route;

#[global_allocator]
static ALLOCATOR: AllocationCounter = AllocationCounter;

#[derive(Deserialize)]
struct Fixture {
    route: Option<route::Route>,
    prompt: String,
    max_tokens: u64,
    args: [String; 2],
    second: Option<[String; 2]>,
    slice_chars: usize,
    transport: Option<String>,
    #[serde(default)]
    mixed_custom: bool,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Command {
    Run {
        sample: usize,
        trace: bool,
        #[serde(default)]
        materialize: bool,
        #[serde(default)]
        apply_changes: bool,
    },
    Finish,
}

fn request(route: &ChatModelRecord, prompt: String, mixed_custom: bool) -> Request {
    Request {
        model: format!("{}:{}", route.provider_id(), route.model_id()),
        context: normalize_context(Context {
            messages: vec![Message::User(UserMessage {
                content: vec![InputContent::Text { text: prompt }],
                timestamp_ms: 0,
            })],
            tools: if mixed_custom {
                mixed_tools()
            } else {
                Vec::new()
            },
            ..Default::default()
        })
        .unwrap(),
        projection: Default::default(),
        transport: TransportPreference::Sse,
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

fn mixed_tools() -> Vec<ToolDef> {
    vec![
        ToolDef {
            name: "write".into(),
            description: "Fixture structured input".into(),
            input_schema: json!({
                "type": "object", "properties": {"path": {"type": "string"}, "content": {"type": "string"}},
                "required": ["path", "content"], "additionalProperties": false,
            }),
            constrained_sampling: None,
        },
        ToolDef {
            name: "write_grammar".into(),
            description: "Fixture grammar input".into(),
            input_schema: json!({"type": "object", "properties": {"source": {"type": "string"}},
                                    "required": ["source"], "additionalProperties": false}),
            constrained_sampling: Some(ConstrainedSampling::Grammar {
                openai_lark: Some("start: /(.|\\n)+/".into()),
                openai_regex: None,
            }),
        },
    ]
}

fn grammar_model(route: &route::Route) -> ModelInfo {
    let wire = route.api.parse().unwrap();
    let source = OpenAiResponsesSourceCompat {
        supports_grammar_tools: Some(true),
        ..Default::default()
    };
    let compat = match wire {
        WireApi::AzureOpenAiResponses => WireCompat::AzureOpenAiResponses(OpenAiResponsesCompat {
            source,
            ..Default::default()
        }),
        WireApi::OpenAiCodexResponses => {
            WireCompat::OpenAiCodexResponses(OpenAiCodexResponsesCompat {
                source,
                ..Default::default()
            })
        }
        WireApi::OpenAiResponses => WireCompat::OpenAiResponses(OpenAiResponsesCompat {
            source,
            ..Default::default()
        }),
        _ => panic!("grammar fixture needs a Responses route"),
    };
    ModelInfo::new(
        &route.model,
        &route.model,
        wire,
        ModelCapabilities::new(128_000, 4_096),
    )
    .with_compat(compat)
    .unwrap()
}

fn tool_fields(tool: &ToolCall) -> Value {
    assert!(tool.arguments_error.is_none());
    json!([
        tool.id,
        tool.name,
        serde_json::from_str::<Value>(&tool.arguments).unwrap()
    ])
}

fn event_fields(event: &AssistantStreamEvent) -> Value {
    use AssistantStreamEvent::*;
    match event {
        Start { .. } => json!(["start"]),
        ThinkingStart { content_index, .. } => json!(["thinking_start", content_index]),
        ThinkingDelta {
            content_index,
            delta,
            ..
        } => json!(["thinking_delta", content_index, delta]),
        ThinkingEnd {
            content_index,
            content,
            ..
        } => json!(["thinking_end", content_index, content]),
        ToolCallStart {
            content_index,
            partial,
        } => {
            let AssistantContent::ToolCall { tool_call } = &partial.content[*content_index] else {
                panic!("tool start is missing the partial tool")
            };
            json!([
                "tool_call_start",
                content_index,
                tool_call.id,
                tool_call.name
            ])
        }
        ToolCallDelta {
            content_index,
            delta,
            ..
        } => json!(["tool_call_delta", content_index, delta]),
        ToolCallEnd {
            content_index,
            tool_call,
            ..
        } => json!(["tool_call_end", content_index, tool_fields(tool_call)]),
        Done { reason, .. } => json!(["done", reason.as_str()]),
        other => panic!("unexpected long tool argument event {other:?}"),
    }
}

fn preview(index: usize, partial: &AssistantMessage) -> Value {
    let AssistantContent::ToolCall { tool_call } = &partial.content[index] else {
        panic!("tool delta is missing its partial tool")
    };
    let raw = &tool_call.arguments;
    let (shape, args) = match serde_json::from_str::<Value>(raw) {
        Ok(value) => ("object", value),
        Err(_) => ("raw_prefix", parse_streaming_json(raw)),
    };
    json!({"shape": shape, "args": args})
}

fn result_fields(message: &AssistantMessage) -> Value {
    let content = message
        .content
        .iter()
        .map(|block| match block {
            AssistantContent::ToolCall { tool_call } => json!(["tool", tool_fields(tool_call)]),
            AssistantContent::RedactedThinking { data } => json!(["redacted", data]),
            other => panic!("unexpected long tool argument result content {other:?}"),
        })
        .collect::<Vec<_>>();
    json!({"content":content,"reason":message.stop_reason.as_str(),"provider":message.provider,"model":message.model})
}

#[derive(Default)]
struct ArgumentDisplay {
    parser: StreamingJsonParser,
    value: Value,
}

impl ArgumentDisplay {
    fn append(&mut self, fragment: &str) {
        for change in self.parser.append(fragment) {
            match change {
                JsonChange::Set { path, value } => match path.as_slice() {
                    [] => self.value = value,
                    [JsonPathSegment::Key(key)] => self.value[key] = value,
                    _ => panic!("unexpected path in the two-string fixture"),
                },
                JsonChange::Append { path, text } => {
                    let [JsonPathSegment::Key(key)] = path.as_slice() else {
                        panic!("unexpected string path in the fixture");
                    };
                    let Some(Value::String(value)) = self.value.get_mut(key) else {
                        panic!("append must follow the initial set");
                    };
                    value.push_str(&text);
                }
            }
        }
    }
}

struct Consumer {
    models: Models,
    record: ChatModelRecord,
    request: Request,
    options: SimpleOptions,
    faux: Option<FauxProvider>,
    args: [String; 2],
    second: Option<[String; 2]>,
    slice_chars: usize,
    mixed_custom: bool,
}

impl Consumer {
    fn new(fixture: Fixture) -> Self {
        let mut faux = None;
        let (models, record) = match fixture.route {
            Some(route) if fixture.mixed_custom => route.register_model(grammar_model(&route)),
            Some(route) => route.register(),
            None => {
                let provider = FauxProvider::new(FauxOptions {
                    api: Some(ApiId::new("faux:q05-tool-arguments")),
                    token_size: (Some(fixture.slice_chars / 4), Some(fixture.slice_chars / 4)),
                    ..Default::default()
                });
                let mut models = Models::new();
                provider.register(&mut models).unwrap();
                let record = provider.default_model();
                faux = Some(provider);
                (models, record)
            }
        };
        let mut request = request(&record, fixture.prompt, fixture.mixed_custom);
        if fixture.transport.as_deref() == Some("websocket") {
            request.transport = TransportPreference::Websocket;
        }
        Self {
            models,
            record,
            request,
            options: SimpleOptions {
                max_tokens: Some(fixture.max_tokens),
                ..Default::default()
            },
            faux,
            args: fixture.args,
            second: fixture.second,
            slice_chars: fixture.slice_chars,
            mixed_custom: fixture.mixed_custom,
        }
    }

    async fn run(
        &self,
        sample: usize,
        trace: bool,
        materialize: bool,
        apply_changes: bool,
    ) -> Value {
        let raw = &self.args[sample];
        let expected: Vec<_> = std::iter::once(raw)
            .chain(self.second.iter().map(|strings| &strings[sample]))
            .map(|text| serde_json::from_str::<Value>(text).unwrap())
            .collect();
        let expected_deltas = if self.mixed_custom {
            raw.len().div_ceil(self.slice_chars)
                + expected[1]["source"]
                    .as_str()
                    .unwrap()
                    .len()
                    .div_ceil(self.slice_chars)
                + 1
        } else {
            std::iter::once(raw)
                .chain(self.second.iter().map(|strings| &strings[sample]))
                .map(|text| text.len().div_ceil(self.slice_chars))
                .sum::<usize>()
        };
        let previous_calls = self.faux.as_ref().map(|faux| {
            let call = faux_tool_call(
                "write",
                expected[0].as_object().unwrap().clone(),
                Some("call_1".into()),
            );
            let mut message = faux_assistant_message([call]);
            message.stop_reason = StopReason::ToolUse;
            faux.set_responses([message.into()]);
            faux.state().call_count
        });
        let mut events = Vec::new();
        let mut previews = Vec::new();
        let mut retained = None;
        let mut deltas = 0;
        let mut event_count = 0;
        let mut view_tools = 0;
        let mut view_units = 0;
        let mut displays: Option<[ArgumentDisplay; 2]> = apply_changes.then(Default::default);
        let window = (!trace).then(AllocationWindow::begin);
        let started = Instant::now();
        let mut stream = self.models.stream_simple(
            self.record.clone(),
            self.request.clone(),
            self.options.clone(),
        );
        while let Some(event) = stream.next().await {
            let event = event.unwrap();
            event_count += 1;
            if let AssistantStreamEvent::ToolCallDelta {
                content_index,
                delta,
                partial,
            } = &event
                && !delta.is_empty()
            {
                deltas += 1;
                if let Some(displays) = &mut displays {
                    displays[*content_index].append(delta);
                    for display in displays {
                        view_tools += 1;
                        view_units += display.value["content"].as_str().map_or(0, str::len);
                    }
                } else if materialize {
                    let message = std::hint::black_box(partial.as_ref());
                    for part in &message.content {
                        if let AssistantContent::ToolCall { tool_call } = part {
                            view_tools += 1;
                            view_units += tool_call.arguments.len();
                        }
                    }
                }
                if trace && [2, expected_deltas / 2, expected_deltas].contains(&deltas) {
                    previews.push(json!([deltas, preview(*content_index, partial)]));
                    if deltas == 2 {
                        retained = Some((*content_index, partial.clone()));
                    }
                }
            }
            if trace {
                events.push(event_fields(&event));
            }
        }
        let result = stream.result().await.unwrap();
        let elapsed = started.elapsed();
        let bytes = window.map(AllocationWindow::finish);
        assert_eq!(deltas, expected_deltas);
        assert_eq!(result.stop_reason, StopReason::ToolUse);
        if let Some(displays) = displays {
            assert_eq!(displays.map(|display| display.value).as_slice(), expected);
        }
        let calls: Vec<_> = result
            .content
            .iter()
            .filter_map(|part| match part {
                AssistantContent::ToolCall { tool_call } => Some(tool_call),
                _ => None,
            })
            .collect();
        assert_eq!(calls.len(), expected.len());
        for (index, (tool_call, args)) in calls.into_iter().zip(expected).enumerate() {
            assert_eq!(
                tool_call.name,
                if self.mixed_custom && index == 1 {
                    "write_grammar"
                } else {
                    "write"
                }
            );
            assert!(tool_call.arguments_error.is_none());
            assert_eq!(
                serde_json::from_str::<Value>(&tool_call.arguments).unwrap(),
                args
            );
        }
        if let Some(faux) = &self.faux {
            assert_eq!(Some(faux.state().call_count - 1), previous_calls);
            assert_eq!(faux.pending_response_count(), 0);
        }
        json!({
            "event_count": event_count, "deltas": deltas, "bytes": bytes,
            "elapsed_ns": elapsed.as_nanos() as u64,
            "view": materialize.then(|| json!({"tools": view_tools, "units": view_units})),
            "trace": trace.then(|| json!({
                "events": events, "previews": previews,
                "retained": retained.map(|(index, partial)| preview(index, &partial)),
                "result": result_fields(&result),
            })),
        })
    }
}

fn emit(value: Value) {
    println!("TOOL_ARGUMENTS_Q05 {value}");
    io::stdout().flush().unwrap();
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "driven by the paired Q05 runner"]
async fn observe_tool_arguments_q05() {
    let (send, mut receive) = tokio::sync::mpsc::channel(1);
    let reader = std::thread::spawn(move || {
        for line in io::stdin().lock().lines() {
            if send.blocking_send(line.unwrap()).is_err() {
                break;
            }
        }
    });
    emit(json!({"ready":true}));
    let fixture = serde_json::from_str(&receive.recv().await.unwrap()).unwrap();
    let consumer = Consumer::new(fixture);
    emit(json!({"initialized":true}));
    while let Some(line) = receive.recv().await {
        match serde_json::from_str(&line).unwrap() {
            Command::Run {
                sample,
                trace,
                materialize,
                apply_changes,
            } => emit(
                consumer
                    .run(sample, trace, materialize, apply_changes)
                    .await,
            ),
            Command::Finish => {
                emit(json!({"finished":true}));
                break;
            }
        }
    }
    drop(receive);
    reader.join().unwrap();
}
