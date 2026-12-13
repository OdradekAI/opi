use std::sync::atomic::Ordering::Relaxed;

use futures_util::StreamExt;
use opi_ai::message::{AssistantContent, ToolCall};
use opi_ai::provider::ProviderError;
use opi_ai::stream::{AssistantStreamEvent, StopReason, ToolCallDeltaPartial};
use opi_ai::{ApiKind, ChatCall};
use serde_json::{Value, json};

use super::{CallWitness, Mode, Sample};

pub(super) fn text(key: &str, index: usize) -> String {
    format!("{key}/{index};")
}

pub(super) async fn read_prefix(call: &mut ChatCall, key: &str) {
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
    assert!(
        matches!(call.next().await.unwrap().unwrap(), AssistantStreamEvent::TextDelta { content_index: 0, delta, .. } if delta == text(key, 0))
    );
}

async fn read_text(call: &mut ChatCall, key: &str, count: usize) -> String {
    for i in 1..count {
        assert!(
            matches!(call.next().await.unwrap().unwrap(), AssistantStreamEvent::TextDelta { content_index: 0, delta, .. } if delta == text(key, i))
        );
    }
    let expected: String = (0..count).map(|i| text(key, i)).collect();
    assert!(
        matches!(call.next().await.unwrap().unwrap(), AssistantStreamEvent::TextEnd { content_index: 0, content, .. } if content == expected)
    );
    expected
}

fn assert_arguments(tool: &ToolCall, args: &str) {
    assert_eq!(tool.id, "call_1");
    assert_eq!(tool.name, "write");
    assert!(tool.arguments_error.is_none());
    assert_eq!(
        serde_json::from_str::<Value>(&tool.arguments).unwrap(),
        serde_json::from_str::<Value>(args).unwrap()
    );
}

async fn read_tools(call: &mut ChatCall, sample: &Sample) -> Vec<ToolCallDeltaPartial> {
    assert!(matches!(
        call.next().await.unwrap().unwrap(),
        AssistantStreamEvent::Start { .. }
    ));
    let AssistantStreamEvent::ToolCallStart {
        content_index: 0,
        partial,
    } = call.next().await.unwrap().unwrap()
    else {
        panic!("missing tool start");
    };
    let AssistantContent::ToolCall { tool_call } = &partial.content[0] else {
        panic!("missing partial")
    };
    assert_eq!(tool_call.id, "call_1");
    assert_eq!(tool_call.name, "write");
    let mut retained = Vec::new();
    let count = sample.args.len().div_ceil(sample.slice_chars);
    for (i, raw) in sample
        .args
        .as_bytes()
        .chunks(sample.slice_chars)
        .enumerate()
    {
        let AssistantStreamEvent::ToolCallDelta {
            content_index: 0,
            delta,
            partial,
        } = call.next().await.unwrap().unwrap()
        else {
            panic!("missing argument delta {i}");
        };
        assert_eq!(delta.as_bytes(), raw);
        if [1, count / 2, count - 1].contains(&i) {
            retained.push(partial);
        }
    }
    let AssistantStreamEvent::ToolCallEnd {
        content_index: 0,
        tool_call,
        ..
    } = call.next().await.unwrap().unwrap()
    else {
        panic!("missing tool end");
    };
    assert_arguments(&tool_call, &sample.args);
    retained
}

pub(super) async fn finish(
    mut call: ChatCall,
    sample: &Sample,
    key: &str,
    chunks: usize,
    proof: &CallWitness,
) -> Value {
    let mode = sample.mode;
    let mut retained = Vec::new();
    let mut text = None;
    match mode {
        Mode::Long => retained = read_tools(&mut call, sample).await,
        Mode::Error => (),
        Mode::Cancel => text = Some(read_text(&mut call, key, 1).await),
        _ => text = Some(read_text(&mut call, key, chunks).await),
    }
    let status = if mode == Mode::Error { 418 } else { 200 };
    let terminal = call.next().await.unwrap();
    assert_eq!(proof.status.load(Relaxed), status);
    let expected = match mode {
        Mode::Cancel => StopReason::Aborted,
        Mode::Error => StopReason::Error,
        Mode::Long => StopReason::ToolUse,
        _ => StopReason::Stop,
    };
    let observed = match &terminal {
        Err(failure) => {
            assert!(matches!(mode, Mode::Error | Mode::Cancel));
            assert_eq!(
                matches!(failure.cause(), ProviderError::Cancelled),
                mode == Mode::Cancel
            );
            failure.message()
        }
        Ok(AssistantStreamEvent::Done { message, reason }) => {
            assert!(!matches!(mode, Mode::Error | Mode::Cancel));
            assert_eq!(*reason, expected);
            message
        }
        other => panic!("unexpected terminal {other:?}"),
    };
    assert!(call.next().await.is_none());
    let outcome = call.result_after_cleanup().await;
    let result = match &outcome {
        Ok(message) => message,
        Err(failure) => failure.message(),
    };
    assert_eq!(observed.content, result.content);
    assert_eq!(observed.usage, result.usage);
    assert_eq!(result.stop_reason, expected);
    assert_eq!(result.model, "gpt-4o");
    assert_eq!(result.provider, "openai");
    assert_eq!(result.api, ApiKind::OpenAi);
    let (deltas, raw, expected_usage) = match mode {
        Mode::Long => {
            let [AssistantContent::ToolCall { tool_call }] = result.content.as_slice() else {
                panic!("missing final tool")
            };
            assert_arguments(tool_call, &sample.args);
            assert_eq!(retained.len(), 3);
            assert!(retained.iter().all(|snapshot| !snapshot.content.is_empty()));
            let count = sample.args.len().div_ceil(sample.slice_chars);
            (count, count + 2, [1, 1, 0, 0, 2])
        }
        Mode::Error => {
            assert!(result.content.is_empty());
            (0, 0, [0; 5])
        }
        _ => {
            assert!(
                matches!(&result.content[..], [AssistantContent::Text { text: actual, .. }] if Some(actual) == text.as_ref())
            );
            assert_eq!(result.response_id.as_deref(), Some(key));
            if mode == Mode::Cancel {
                (1, 1, [0; 5])
            } else {
                (chunks, chunks + 1, [11, 5, 0, 0, 16])
            }
        }
    };
    let usage = &result.usage;
    assert_eq!(
        [
            u64::from(usage.input_tokens),
            u64::from(usage.output_tokens),
            u64::from(usage.cache_read_tokens),
            u64::from(usage.cache_write_tokens),
            usage.total_tokens.unwrap_or_default()
        ],
        expected_usage
    );
    assert_eq!(proof.raw.load(Relaxed), raw);
    json!({"status": status, "raw": raw, "deltas": deltas, "stop": expected.as_str(), "usage": expected_usage,
        "delivery": if outcome.is_err() { "typed-error" } else { "success" }})
}
