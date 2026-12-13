//! Canonical transcript serialization for Pi HTTP consumers.

use crate::message::{AssistantContent, Message, ToolCall, ToolDef};
use crate::model_info::ThinkingLevel;
use crate::stream::{StopReason, Usage};

pub(crate) fn reasoning_wire(level: ThinkingLevel) -> &'static str {
    match level {
        ThinkingLevel::None => "off",
        ThinkingLevel::Minimal => "minimal",
        ThinkingLevel::Low => "low",
        ThinkingLevel::Medium => "medium",
        ThinkingLevel::High => "high",
        ThinkingLevel::XHigh => "xhigh",
        ThinkingLevel::Max => "max",
    }
}

fn tool_def_value(tool: &ToolDef) -> serde_json::Value {
    let mut value = serde_json::json!({
        "name": tool.name,
        "description": tool.description,
        "parameters": tool.input_schema,
    });
    if let Some(constrained) = &tool.constrained_sampling {
        value["constrainedSampling"] =
            serde_json::to_value(constrained).unwrap_or(serde_json::Value::Null);
    }
    value
}

fn input_content_value(content: &crate::message::InputContent) -> serde_json::Value {
    match content {
        crate::message::InputContent::Text { text } => {
            serde_json::json!({"type": "text", "text": text})
        }
        crate::message::InputContent::Image { source, media_type } => {
            serde_json::json!({
                "type": "image",
                "data": image_data(source),
                "mimeType": media_type.as_str(),
            })
        }
    }
}

fn image_data(source: &crate::message::ImageSource) -> String {
    match source {
        crate::message::ImageSource::Base64 { data } => data.clone(),
        crate::message::ImageSource::Url { url } => url.clone(),
        crate::message::ImageSource::Bytes { data } => {
            use base64::Engine;
            base64::engine::general_purpose::STANDARD.encode(data)
        }
    }
}

fn output_content_value(content: &crate::message::OutputContent) -> serde_json::Value {
    match content {
        crate::message::OutputContent::Text { text } => {
            serde_json::json!({"type": "text", "text": text})
        }
        crate::message::OutputContent::Image { source, media_type } => {
            serde_json::json!({
                "type": "image",
                "data": image_data(source),
                "mimeType": media_type.as_str(),
            })
        }
    }
}

fn stop_reason_wire(reason: StopReason) -> &'static str {
    match reason {
        StopReason::Pending => "pending",
        StopReason::Stop => "stop",
        StopReason::Length => "length",
        StopReason::ToolUse => "toolUse",
        StopReason::Error => "error",
        StopReason::Aborted => "aborted",
        // Deferred pending turns serialize with pi's stopReason vocabulary;
        // radius wire support for pending handles is a future adapter slice.
        StopReason::Deferred => "deferred",
    }
}

fn usage_wire(usage: &Usage) -> serde_json::Value {
    let cost = &usage.cost;
    let mut value = serde_json::json!({
        "input": usage.input_tokens,
        "output": usage.output_tokens,
        "cacheRead": usage.cache_read_tokens,
        "cacheWrite": usage.cache_write_tokens,
        "totalTokens": usage.total_tokens.unwrap_or_else(|| usage.bucket_total_tokens()),
        "cost": {
            "input": cost.input_cost,
            "output": cost.output_cost,
            "cacheRead": cost.cache_read_cost,
            "cacheWrite": cost.cache_write_cost,
            "total": cost.total,
        }
    });
    if let Some(cache_write_1h) = usage.cache_write_1h_tokens {
        value["cacheWrite1h"] = serde_json::json!(cache_write_1h);
    }
    if let Some(reasoning) = usage.reasoning_tokens {
        value["reasoning"] = serde_json::json!(reasoning);
    }
    if cost.total_from_provider {
        value["cost"]["totalFromProvider"] = serde_json::json!(true);
    }
    value
}

fn assistant_content_value(content: &AssistantContent) -> serde_json::Value {
    match content {
        AssistantContent::Text { text, signature } => {
            let mut value = serde_json::json!({"type": "text", "text": text});
            if let Some(signature) = signature {
                value["textSignature"] = serde_json::json!(signature);
            }
            value
        }
        AssistantContent::Thinking {
            thinking,
            signature,
        } => {
            let mut value = serde_json::json!({"type": "thinking", "thinking": thinking});
            if let Some(signature) = signature {
                value["thinkingSignature"] = serde_json::json!(signature);
            }
            value
        }
        AssistantContent::RedactedThinking { data } => serde_json::json!({
            "type": "thinking",
            "thinking": "",
            "thinkingSignature": data,
            "redacted": true,
        }),
        AssistantContent::ToolCall { tool_call } => {
            let (arguments, arguments_error) = tool_arguments_value(tool_call);
            let mut value = serde_json::json!({
                "type": "toolCall",
                "id": tool_call.id,
                "name": tool_call.name,
                "arguments": arguments,
            });
            if let Some(namespace) = &tool_call.namespace {
                value["namespace"] = serde_json::json!(namespace);
            }
            if let Some(signature) = &tool_call.signature {
                value["thoughtSignature"] = serde_json::json!(signature);
            }
            if let Some(error) = arguments_error {
                value["argumentsError"] = serde_json::json!(error);
            }
            value
        }
    }
}

fn tool_arguments_value(tool_call: &ToolCall) -> (serde_json::Value, Option<String>) {
    if let Some(error) = &tool_call.arguments_error {
        return (serde_json::json!({}), Some(error.clone()));
    }
    match serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&tool_call.arguments) {
        Ok(map) => (serde_json::Value::Object(map), None),
        Err(_) => (
            serde_json::json!({}),
            Some("tool arguments were not a JSON object".to_owned()),
        ),
    }
}

fn assistant_api_wire(message: &crate::message::AssistantMessage) -> &str {
    let family = match &message.api {
        crate::ApiKind::Anthropic => "anthropic-messages",
        crate::ApiKind::OpenAi => "openai-completions",
        crate::ApiKind::Google => "google-generative-ai",
        crate::ApiKind::Mistral => "mistral-conversations",
        crate::ApiKind::Custom(id) => return id.as_str(),
    };
    message.wire.map_or(family, crate::WireApi::as_str)
}

/// Project one canonical chronology message into pi's camelCase wire JSON.
pub(crate) fn to_pi_wire_message(message: &Message) -> serde_json::Value {
    match message {
        Message::System(system) => {
            let mut value = serde_json::json!({
                "role": "system",
                "content": system.content,
            });
            if !system.sections.is_empty() {
                let mut sections = serde_json::Map::new();
                for section in &system.sections {
                    sections.insert(
                        section.name.clone(),
                        section
                            .value
                            .clone()
                            .map(serde_json::Value::String)
                            .unwrap_or(serde_json::Value::Null),
                    );
                }
                value["sections"] = serde_json::Value::Object(sections);
            }
            if !system.tools_added.is_empty() {
                value["toolsAdded"] = serde_json::Value::Array(
                    system.tools_added.iter().map(tool_def_value).collect(),
                );
            }
            if !system.tools_removed.is_empty() {
                value["toolsRemoved"] = serde_json::Value::Array(
                    system
                        .tools_removed
                        .iter()
                        .map(|tool| serde_json::json!({"name": tool.name}))
                        .collect(),
                );
            }
            value["timestamp"] = serde_json::json!(system.timestamp_ms);
            value
        }
        Message::User(user) => {
            let content = if user.content.len() == 1
                && matches!(user.content[0], crate::message::InputContent::Text { .. })
            {
                let crate::message::InputContent::Text { text } = &user.content[0] else {
                    unreachable!("single text content checked above");
                };
                serde_json::json!(text)
            } else {
                serde_json::Value::Array(user.content.iter().map(input_content_value).collect())
            };
            serde_json::json!({
                "role": "user",
                "content": content,
                "timestamp": user.timestamp_ms,
            })
        }
        Message::Assistant(assistant) => {
            let mut value = serde_json::json!({
                "role": "assistant",
                "content": assistant
                    .content
                    .iter()
                    .map(assistant_content_value)
                    .collect::<Vec<_>>(),
                "api": assistant_api_wire(assistant),
                "provider": assistant.provider,
                "model": assistant.model,
                "usage": usage_wire(&assistant.usage),
                "stopReason": stop_reason_wire(assistant.stop_reason),
                "timestamp": assistant.timestamp_ms,
            });
            if let Some(model) = &assistant.response_model {
                value["responseModel"] = serde_json::json!(model);
            }
            if let Some(id) = &assistant.response_id {
                value["responseId"] = serde_json::json!(id);
            }
            if let Some(reason) = &assistant.raw_stop_reason {
                value["rawStopReason"] = serde_json::json!(reason);
            }
            if let Some(level) = &assistant.provider_thinking_level {
                value["providerThinkingLevel"] = serde_json::json!(level);
            }
            if let Some(error) = &assistant.error_message {
                value["errorMessage"] = serde_json::json!(error);
            }
            value
        }
        Message::ToolResult(tool) => {
            let mut value = serde_json::json!({
                "role": "toolResult",
                "toolCallId": tool.tool_call_id,
                "toolName": tool.tool_name,
                "content": tool
                    .content
                    .iter()
                    .map(output_content_value)
                    .collect::<Vec<_>>(),
                "isError": tool.is_error,
                "timestamp": tool.timestamp_ms,
            });
            if let Some(details) = &tool.details {
                value["details"] = details.clone();
            }
            value
        }
    }
}
