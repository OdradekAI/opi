//! Event projection shared by the two stdio protocols.

use std::collections::HashMap;

use opi_agent::{AgentMessage, AgentSubscription, event::AgentEvent};
use opi_ai::message::{AssistantContent, AssistantMessage, Message, ToolCall};
use opi_ai::stream::{AssistantStreamEvent, StopReason};
use serde::Serialize;

pub(crate) struct OutputEventSubscription(Option<AgentSubscription>);

impl OutputEventSubscription {
    pub(crate) fn new(subscription: AgentSubscription) -> Self {
        Self(Some(subscription))
    }
}

impl Drop for OutputEventSubscription {
    fn drop(&mut self) {
        if let Some(subscription) = self.0.take() {
            subscription.unsubscribe();
        }
    }
}

#[derive(Serialize)]
#[serde(untagged)]
pub(crate) enum ProjectedEvent<'a> {
    Agent(&'a AgentEvent),
    End(AgentEndEvent<'a>),
    ToolUpdate(ToolMessageUpdate<'a>),
}

#[derive(Serialize)]
#[serde(tag = "type")]
pub(crate) enum AgentEndEvent<'a> {
    AgentEnd { messages: &'a [AgentMessage] },
}

#[derive(Serialize)]
#[serde(tag = "type")]
pub(crate) enum ToolMessageUpdate<'a> {
    MessageUpdate { assistant_event: ToolUpdate<'a> },
}

#[derive(Serialize)]
#[serde(tag = "type")]
pub(crate) enum ToolUpdate<'a> {
    #[serde(rename = "tool_call_start")]
    Start {
        content_index: usize,
        id: &'a str,
        tool_name: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        namespace: Option<&'a str>,
        arguments: &'a str,
    },
    #[serde(rename = "tool_call_delta")]
    Delta {
        content_index: usize,
        keep_bytes: usize,
        delta: &'a str,
    },
    #[serde(rename = "tool_call_end")]
    End {
        content_index: usize,
        tool_call: &'a ToolCall,
    },
}

#[derive(Default)]
pub(crate) struct EventProjection {
    previews: HashMap<usize, String>,
}

impl EventProjection {
    pub(crate) fn project<'a>(
        &mut self,
        view: opi_agent::event::AgentEventView<'a>,
    ) -> Option<ProjectedEvent<'a>> {
        use opi_agent::event::AgentEventView;
        let event = match view {
            AgentEventView::ToolCallDelta {
                content_index,
                arguments,
            } => {
                let previous = self.previews.get_mut(&content_index)?;
                let arguments = arguments?;
                let keep_bytes = common_utf8_prefix(previous, arguments);
                let delta = &arguments[keep_bytes..];
                previous.truncate(keep_bytes);
                previous.push_str(delta);
                return Some(ProjectedEvent::ToolUpdate(
                    ToolMessageUpdate::MessageUpdate {
                        assistant_event: ToolUpdate::Delta {
                            content_index,
                            keep_bytes,
                            delta,
                        },
                    },
                ));
            }
            AgentEventView::Event(event) => event,
        };
        match event {
            AgentEvent::MessageUpdate {
                assistant_event, ..
            } => {
                if let Some(assistant_event) = self.tool_update(assistant_event) {
                    return Some(ProjectedEvent::ToolUpdate(
                        ToolMessageUpdate::MessageUpdate { assistant_event },
                    ));
                }
            }
            AgentEvent::AgentStart
            | AgentEvent::TurnStart
            | AgentEvent::MessageStart { .. }
            | AgentEvent::MessageEnd { .. }
            | AgentEvent::AgentEnd { .. } => self.previews.clear(),
            _ => {}
        }
        project_lifecycle_event(event)
    }

    // Each patch uses the Agent's public preview. Provider fragments may
    // contain pieces of secrets and are redacted before subscription delivery.
    fn tool_update<'a>(&mut self, event: &'a AssistantStreamEvent) -> Option<ToolUpdate<'a>> {
        match event {
            AssistantStreamEvent::ToolCallStart {
                content_index,
                partial,
            } => {
                let call = tool_call_at(partial, *content_index)?;
                self.previews.insert(*content_index, call.arguments.clone());
                Some(ToolUpdate::Start {
                    content_index: *content_index,
                    id: &call.id,
                    tool_name: &call.name,
                    namespace: call.namespace.as_deref(),
                    arguments: &call.arguments,
                })
            }
            AssistantStreamEvent::ToolCallEnd {
                content_index,
                tool_call,
                ..
            } => {
                self.previews.remove(content_index)?;
                Some(ToolUpdate::End {
                    content_index: *content_index,
                    tool_call,
                })
            }
            _ => None,
        }
    }
}

fn common_utf8_prefix(previous: &str, next: &str) -> usize {
    // A growing preview usually shares all but its closing JSON punctuation.
    // Compare complete blocks before finding the exact byte and UTF-8 boundary.
    const BLOCK: usize = 64;
    let previous_bytes = previous.as_bytes();
    let next_bytes = next.as_bytes();
    // Most growing JSON previews only replace a closing quote and brace.
    // A single slice comparison lets the platform compare the stable prefix.
    let stable = previous_bytes.len().saturating_sub(2);
    if let Some(tail) = next_bytes.strip_prefix(&previous_bytes[..stable]) {
        let mut end = stable
            + previous_bytes[stable..]
                .iter()
                .zip(tail)
                .take_while(|(a, b)| a == b)
                .count();
        while !next.is_char_boundary(end) {
            end -= 1;
        }
        return end;
    }
    let (previous_blocks, _) = previous_bytes.as_chunks::<BLOCK>();
    let (next_blocks, _) = next_bytes.as_chunks::<BLOCK>();
    let blocks = previous_blocks
        .iter()
        .zip(next_blocks)
        .take_while(|(left, right)| left == right)
        .count();
    let offset = blocks * BLOCK;
    let mut end = offset
        + previous_bytes[offset..]
            .iter()
            .zip(&next_bytes[offset..])
            .take_while(|(left, right)| left == right)
            .count();
    while !next.is_char_boundary(end) {
        end -= 1;
    }
    end
}

fn tool_call_at(message: &AssistantMessage, index: usize) -> Option<&ToolCall> {
    match message.content.get(index)? {
        AssistantContent::ToolCall { tool_call } => Some(tool_call),
        _ => None,
    }
}

// A product MessageStart marks assistant streaming.
fn project_lifecycle_event(event: &AgentEvent) -> Option<ProjectedEvent<'_>> {
    match event {
        AgentEvent::MessageStart {
            message: AgentMessage::Llm(Message::Assistant(message)),
        } => (!matches!(message.stop_reason, StopReason::Aborted | StopReason::Error))
            .then_some(ProjectedEvent::Agent(event)),
        AgentEvent::MessageEnd {
            message: AgentMessage::Llm(Message::Assistant(message)),
        }
        | AgentEvent::TurnEnd {
            message: AgentMessage::Llm(Message::Assistant(message)),
            ..
        } => (message.stop_reason != StopReason::Aborted).then_some(ProjectedEvent::Agent(event)),
        AgentEvent::MessageStart { .. }
        | AgentEvent::MessageEnd { .. }
        | AgentEvent::ToolExecutionUpdate { .. } => None,
        AgentEvent::MessageUpdate {
            assistant_event, ..
        } => matches!(
            assistant_event.as_ref(),
            AssistantStreamEvent::TextDelta { .. }
                | AssistantStreamEvent::ThinkingStart { .. }
                | AssistantStreamEvent::ThinkingDelta { .. }
                | AssistantStreamEvent::ThinkingEnd { .. }
        )
        .then_some(ProjectedEvent::Agent(event)),
        AgentEvent::AgentEnd { messages, .. } => {
            Some(ProjectedEvent::End(AgentEndEvent::AgentEnd { messages }))
        }
        _ => Some(ProjectedEvent::Agent(event)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opi_ai::test_support::base_assistant;
    use serde_json::{Value, json};

    fn assistant_event(index: usize, call: ToolCall, phase: &str) -> AgentEvent {
        let mut partial = base_assistant();
        partial
            .content
            .resize_with(index, || AssistantContent::Text {
                text: String::new(),
                signature: None,
            });
        partial.content.push(AssistantContent::ToolCall {
            tool_call: call.clone(),
        });
        let message = AgentMessage::Llm(Message::Assistant(partial.clone()));
        let assistant_event = match phase {
            "start" => AssistantStreamEvent::ToolCallStart {
                content_index: index,
                partial,
            },
            "delta" => AssistantStreamEvent::ToolCallDelta {
                content_index: index,
                delta: "untrusted-raw-delta".into(),
                partial: partial.into(),
            },
            "end" => AssistantStreamEvent::ToolCallEnd {
                content_index: index,
                partial,
                tool_call: call,
            },
            _ => unreachable!(),
        };
        AgentEvent::MessageUpdate {
            message,
            assistant_event: Box::new(assistant_event),
        }
        .redacted_for_public()
    }

    fn call(index: usize, arguments: Value) -> ToolCall {
        ToolCall {
            id: format!("fixture-{index}"),
            name: "fixture".into(),
            namespace: Some("fixture-namespace".into()),
            arguments: arguments.to_string(),
            arguments_error: None,
            signature: None,
        }
    }

    fn view(event: &AgentEvent) -> opi_agent::event::AgentEventView<'_> {
        use opi_agent::event::AgentEventView;
        if let AgentEvent::MessageUpdate {
            assistant_event, ..
        } = event
            && let AssistantStreamEvent::ToolCallDelta {
                content_index,
                partial,
                ..
            } = assistant_event.as_ref()
        {
            return AgentEventView::ToolCallDelta {
                content_index: *content_index,
                arguments: tool_call_at(partial, *content_index)
                    .map(|call| call.arguments.as_str()),
            };
        }
        AgentEventView::Event(event)
    }

    fn tool_update(projection: &mut EventProjection, event: &AgentEvent) -> Value {
        let row =
            serde_json::to_value(projection.project(view(event)).expect("tool update")).unwrap();
        assert_eq!(row["type"], "MessageUpdate");
        assert!(row.get("message").is_none());
        assert!(row["assistant_event"].get("partial").is_none());
        assert!(!row.to_string().contains("untrusted-raw-delta"));
        row["assistant_event"].clone()
    }

    #[test]
    fn projection_rebuilds_interleaved_redacted_previews_at_utf8_boundaries() {
        let mut projection = EventProjection::default();
        let mut previews = [String::new(), String::new()];
        for (index, preview) in previews.iter_mut().enumerate() {
            let event = assistant_event(index, call(index, json!({})), "start");
            let row = tool_update(&mut projection, &event);
            assert_eq!(row["content_index"], index);
            assert_eq!(row["id"], format!("fixture-{index}"));
            assert_eq!(row["namespace"], "fixture-namespace");
            *preview = row["arguments"].as_str().unwrap().into();
        }

        for (index, text) in [
            (0, "é"),
            (1, "separate"),
            (0, "ê"),
            (1, "separate"),
            (1, "separate✓"),
        ] {
            let event = assistant_event(
                index,
                call(index, json!({"note": text, "api_key": "private-value"})),
                "delta",
            );
            let row = tool_update(&mut projection, &event);
            assert_eq!(row["type"], "tool_call_delta");
            assert_eq!(row["content_index"], index);
            let keep = row["keep_bytes"].as_u64().unwrap() as usize;
            assert!(previews[index].is_char_boundary(keep));
            previews[index].truncate(keep);
            previews[index].push_str(row["delta"].as_str().unwrap());
            assert_eq!(
                serde_json::from_str::<Value>(&previews[index]).unwrap(),
                json!({"note": text, "api_key": "[REDACTED]"})
            );
        }

        let event = assistant_event(1, call(1, json!({"note": "revised"})), "end");
        let row = tool_update(&mut projection, &event);
        assert_eq!(row["type"], "tool_call_end");
        assert_eq!(row["tool_call"]["arguments"], r#"{"note":"revised"}"#);

        // A failed stream or a new prompt can reuse an unfinished block's index.
        let message = AgentMessage::Llm(Message::Assistant(base_assistant()));
        let end = AgentEvent::AgentEnd {
            messages: vec![message.clone()],
            new_messages: vec![message.clone()],
        };
        assert_eq!(
            serde_json::to_value(projection.project(view(&end))).unwrap(),
            json!({"type": "AgentEnd", "messages": [&message]})
        );
        let late = assistant_event(0, call(0, json!({"note": "late"})), "delta");
        assert!(projection.project(view(&late)).is_none());
        assert!(projection.project(view(&event)).is_none());
    }

    #[test]
    fn long_tool_updates_serialize_only_changed_suffixes() {
        for count in [128, 256] {
            let mut projection = EventProjection::default();
            let _ = tool_update(
                &mut projection,
                &assistant_event(0, call(0, json!({"note": ""})), "start"),
            );
            let mut sum = 0;
            for step in 1..=count {
                let event = assistant_event(
                    0,
                    call(0, json!({"note": "argument ".repeat(step)})),
                    "delta",
                );
                let row = tool_update(&mut projection, &event);
                assert_eq!(row["delta"], "argument \"}");
                sum += row.to_string().len();
            }
            assert!(sum < count * 100, "output bytes: {sum}");
        }
    }

    #[test]
    fn prefix_ends_before_a_differing_character_split_across_blocks() {
        let shared = "x".repeat(63);
        let before = format!("{shared}é former");
        let after = format!("{shared}ê next");
        assert_eq!(common_utf8_prefix(&before, &after), shared.len());
        assert_eq!(common_utf8_prefix(&before, &before), before.len());
        assert_eq!(common_utf8_prefix(&before, &shared), shared.len());
        assert_eq!(common_utf8_prefix(&before, ""), 0);
    }
}
