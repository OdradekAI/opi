//! Mapping from stripped Pi proxy events to canonical assistant snapshots.

use std::collections::{BTreeMap, HashMap};
use std::time::Instant;

use serde::Deserialize;
use serde_json::{Map, Value};

use crate::ApiKind;
use crate::message::{AssistantContent, AssistantMessage, ToolCall};
use crate::provider::ProviderError;
use crate::stream::{AssistantStreamEvent as Event, CostBreakdown, StopReason, Usage};
use crate::streaming_json::ToolCallArgumentsStream;
use crate::types::ApiId;

use super::stream_error;

#[derive(Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
enum ProxyEvent {
    Start,
    TextStart {
        content_index: usize,
    },
    TextDelta {
        content_index: usize,
        delta: String,
    },
    TextEnd {
        content_index: usize,
        content_signature: Option<String>,
    },
    ThinkingStart {
        content_index: usize,
    },
    ThinkingDelta {
        content_index: usize,
        delta: String,
    },
    ThinkingEnd {
        content_index: usize,
        content_signature: Option<String>,
    },
    ToolcallStart {
        content_index: usize,
        id: String,
        tool_name: String,
    },
    ToolcallDelta {
        content_index: usize,
        delta: String,
    },
    ToolcallEnd {
        content_index: usize,
        tool_call: ProxyToolCall,
    },
    Done {
        reason: Completion,
        usage: ProxyUsage,
        provider_thinking_level: Option<String>,
    },
    Error {
        reason: Failure,
        usage: ProxyUsage,
        provider_thinking_level: Option<String>,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
enum Completion {
    Stop,
    Length,
    ToolUse,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
enum Failure {
    Aborted,
    Error,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProxyToolCall {
    id: String,
    name: String,
    arguments: Map<String, Value>,
    namespace: Option<String>,
    arguments_error: Option<String>,
    thought_signature: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProxyUsage {
    input: u32,
    output: u32,
    cache_read: u32,
    cache_write: u32,
    cache_write1h: Option<u64>,
    reasoning: Option<u64>,
    total_tokens: u64,
    cost: ProxyCost,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProxyCost {
    input: f64,
    output: f64,
    cache_read: f64,
    cache_write: f64,
    total: f64,
    #[serde(default)]
    total_from_provider: bool,
}

pub(super) struct ProxyEvents {
    message: AssistantMessage,
    blocks: BTreeMap<usize, AssistantContent>,
    tool_arguments: HashMap<usize, ToolCallArgumentsStream>,
    started: Option<Instant>,
}

impl ProxyEvents {
    pub(super) fn new(provider: String, model: String, id: ApiId) -> Self {
        let wire = id.as_str().parse().ok();
        let api = wire.map_or_else(|| ApiKind::Custom(id), ApiKind::for_wire);
        let mut message = crate::stream::setup_failure_message(&ProviderError::Cancelled);
        message.provider = provider;
        message.model = model;
        message.api = api;
        message.wire = wire;
        message.stop_reason = StopReason::Pending;
        message.error_message = None;
        message.usage.total_tokens = Some(0);
        Self {
            message,
            blocks: BTreeMap::new(),
            tool_arguments: HashMap::new(),
            started: None,
        }
    }

    fn partial(&self) -> AssistantMessage {
        self.partial_snapshot().into_message()
    }

    fn partial_snapshot(&self) -> crate::stream::ToolCallDeltaPartial {
        let mut partial = self.message.clone();
        partial.content = self.blocks.values().cloned().collect();
        let previews = self
            .blocks
            .keys()
            .enumerate()
            .filter_map(|(index, key)| {
                self.tool_arguments
                    .get(key)
                    .map(|args| (index, args.preview()))
            })
            .collect();
        crate::stream::ToolCallDeltaPartial::with_arguments(partial, previews)
    }

    fn finish(&self, reason: StopReason) -> AssistantMessage {
        let mut message = self.partial();
        message.stop_reason = reason;
        if let Some(started) = self.started {
            message.duration_ms = u64::try_from(started.elapsed().as_millis()).ok();
        }
        message
    }

    pub(super) fn failure(&self, cause: ProviderError) -> ProviderError {
        let (reason, description) = match &cause {
            ProviderError::Cancelled => (StopReason::Aborted, "Request aborted by user".to_owned()),
            ProviderError::StreamError(summary) | ProviderError::AuthFailed(summary) => {
                (StopReason::Error, summary.as_str().to_owned())
            }
            _ => (StopReason::Error, cause.to_string()),
        };
        let mut message = self.finish(reason);
        message.error_message = Some(description);
        cause.with_partial(message)
    }

    fn set_usage(&mut self, usage: ProxyUsage, provider_thinking_level: Option<String>) {
        self.message.usage = Usage {
            total_tokens: Some(usage.total_tokens),
            cost: CostBreakdown {
                input_cost: usage.cost.input,
                output_cost: usage.cost.output,
                cache_read_cost: usage.cost.cache_read,
                cache_write_cost: usage.cost.cache_write,
                total: usage.cost.total,
                total_from_provider: usage.cost.total_from_provider,
            },
            ..Usage::reported(
                usage.input,
                usage.output,
                usage.cache_read,
                usage.cache_write,
                usage.cache_write1h,
                usage.reasoning,
            )
        };
        self.message.provider_thinking_level = provider_thinking_level;
    }

    pub(super) fn accept(&mut self, frame: &str) -> Result<Option<Event>, ProviderError> {
        let wire: ProxyEvent = serde_json::from_str(frame)
            .map_err(|_| stream_error("Invalid Pi stream proxy event"))?;
        let event = match wire {
            ProxyEvent::Unknown => return Ok(None),
            ProxyEvent::Start => {
                if self.started.replace(Instant::now()).is_some() {
                    return Err(stream_error("Pi stream proxy sent a second start event"));
                }
                Event::Start {
                    partial: self.partial(),
                }
            }
            ProxyEvent::TextStart { content_index } => {
                self.blocks.insert(
                    content_index,
                    AssistantContent::Text {
                        text: String::new(),
                        signature: None,
                    },
                );
                Event::TextStart {
                    content_index,
                    partial: self.partial(),
                }
            }
            ProxyEvent::TextDelta {
                content_index,
                delta,
            } => {
                let Some(AssistantContent::Text { text, .. }) = self.blocks.get_mut(&content_index)
                else {
                    return Err(stream_error("Received text_delta for non-text content"));
                };
                text.push_str(&delta);
                Event::TextDelta {
                    content_index,
                    delta,
                    partial: self.partial(),
                }
            }
            ProxyEvent::TextEnd {
                content_index,
                content_signature,
            } => {
                let Some(AssistantContent::Text { text, signature }) =
                    self.blocks.get_mut(&content_index)
                else {
                    return Err(stream_error("Received text_end for non-text content"));
                };
                *signature = content_signature;
                Event::TextEnd {
                    content_index,
                    content: text.clone(),
                    partial: self.partial(),
                }
            }
            ProxyEvent::ThinkingStart { content_index } => {
                self.blocks.insert(
                    content_index,
                    AssistantContent::Thinking {
                        thinking: String::new(),
                        signature: None,
                    },
                );
                Event::ThinkingStart {
                    content_index,
                    partial: self.partial(),
                }
            }
            ProxyEvent::ThinkingDelta {
                content_index,
                delta,
            } => {
                let Some(AssistantContent::Thinking { thinking, .. }) =
                    self.blocks.get_mut(&content_index)
                else {
                    return Err(stream_error(
                        "Received thinking_delta for non-thinking content",
                    ));
                };
                thinking.push_str(&delta);
                Event::ThinkingDelta {
                    content_index,
                    delta,
                    partial: self.partial(),
                }
            }
            ProxyEvent::ThinkingEnd {
                content_index,
                content_signature,
            } => {
                let Some(AssistantContent::Thinking {
                    thinking,
                    signature,
                }) = self.blocks.get_mut(&content_index)
                else {
                    return Err(stream_error(
                        "Received thinking_end for non-thinking content",
                    ));
                };
                *signature = content_signature;
                Event::ThinkingEnd {
                    content_index,
                    content: thinking.clone(),
                    partial: self.partial(),
                }
            }
            ProxyEvent::ToolcallStart {
                content_index,
                id,
                tool_name,
            } => {
                self.blocks.insert(
                    content_index,
                    AssistantContent::ToolCall {
                        tool_call: ToolCall {
                            id,
                            name: tool_name,
                            arguments: "{}".to_owned(),
                            namespace: None,
                            arguments_error: None,
                            signature: None,
                        },
                    },
                );
                self.tool_arguments
                    .insert(content_index, ToolCallArgumentsStream::new());
                Event::ToolCallStart {
                    content_index,
                    partial: self.partial(),
                }
            }
            ProxyEvent::ToolcallDelta {
                content_index,
                delta,
            } => {
                if !matches!(
                    self.blocks.get(&content_index),
                    Some(AssistantContent::ToolCall { .. })
                ) {
                    return Err(stream_error(
                        "Received toolcall_delta for non-toolCall content",
                    ));
                };
                let arguments = self
                    .tool_arguments
                    .get_mut(&content_index)
                    .ok_or_else(|| stream_error("Received toolcall_delta after toolcall_end"))?;
                arguments.append(&delta);
                arguments.update_preview();
                Event::ToolCallDelta {
                    content_index,
                    delta,
                    partial: self.partial_snapshot(),
                }
            }
            ProxyEvent::ToolcallEnd {
                content_index,
                tool_call,
            } => {
                let Some(AssistantContent::ToolCall { tool_call: block }) =
                    self.blocks.get_mut(&content_index)
                else {
                    return Ok(None);
                };
                self.tool_arguments.remove(&content_index);
                let tool_call = ToolCall {
                    id: tool_call.id,
                    name: tool_call.name,
                    arguments: Value::Object(tool_call.arguments).to_string(),
                    namespace: tool_call.namespace,
                    arguments_error: tool_call
                        .arguments_error
                        .map(|error| crate::errors::safe_excerpt(&error)),
                    signature: tool_call.thought_signature,
                };
                *block = tool_call.clone();
                Event::ToolCallEnd {
                    content_index,
                    tool_call,
                    partial: self.partial(),
                }
            }
            ProxyEvent::Done {
                reason,
                usage,
                provider_thinking_level,
            } => {
                if self.started.is_none() || !self.tool_arguments.is_empty() {
                    return Err(stream_error(
                        "Pi stream proxy completed before the response was fully formed",
                    ));
                }
                let reason = match reason {
                    Completion::Stop => StopReason::Stop,
                    Completion::Length => StopReason::Length,
                    Completion::ToolUse => StopReason::ToolUse,
                };
                self.set_usage(usage, provider_thinking_level);
                Event::Done {
                    reason,
                    message: self.finish(reason),
                }
            }
            ProxyEvent::Error {
                reason,
                usage,
                provider_thinking_level,
            } => {
                self.set_usage(usage, provider_thinking_level);
                return Err(match reason {
                    Failure::Aborted => ProviderError::Cancelled,
                    Failure::Error => stream_error("Proxy reported a stream error"),
                });
            }
        };
        Ok(Some(event))
    }
}
