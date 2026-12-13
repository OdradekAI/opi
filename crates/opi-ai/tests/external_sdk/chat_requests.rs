//! Public request and result helpers for the external SDK probes.

use opi_ai::message::{AssistantContent, InputContent, Message, UserMessage};
use opi_ai::provider::Request;
use opi_ai::transcript::{Context, normalize_context};

pub(crate) fn base_request(model: &str) -> Request {
    Request {
        projection: Default::default(),
        transport: Default::default(),
        model: model.to_owned(),
        context: normalize_context(Context::default()).unwrap(),
        max_tokens: Some(256),
        temperature: None,
        sampling_params: Default::default(),
        thinking: Default::default(),
        stop_sequences: vec![],
        metadata: None,
        cancel: Default::default(),
        timeout: None,
        extra_headers: vec![],
        cache_retention: Default::default(),
        session_id: None,
        telemetry_context: None,
        callbacks: Default::default(),
    }
}

pub(crate) fn user_request(model: &str, text: &str) -> Request {
    let mut request = base_request(model);
    request.context = normalize_context(Context {
        system_prompt: None,
        messages: vec![Message::User(UserMessage {
            content: vec![InputContent::Text {
                text: text.to_owned(),
            }],
            timestamp_ms: 0,
        })],
        tools: vec![],
    })
    .unwrap();
    request
}

pub(crate) fn message_text(message: &opi_ai::message::AssistantMessage) -> String {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            AssistantContent::Text { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect()
}
