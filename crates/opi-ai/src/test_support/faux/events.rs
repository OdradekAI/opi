use std::task::{Poll, ready};
use std::time::Duration;

use futures_util::future::BoxFuture;
use futures_util::stream;
use rand::Rng;
use tokio_util::sync::CancellationToken;

use crate::message::{AssistantContent, AssistantMessage};
use crate::provider::{EventStream, ProviderError, ProviderErrorSummary};
use crate::stream::{AssistantStreamEvent, StopReason};
use crate::streaming_json::ToolCallArgumentsStream;

use super::{faux_assistant_message, faux_error, faux_text, faux_thinking, usage};

#[derive(Clone, Copy)]
pub(super) struct Pacing {
    min: usize,
    max: usize,
    rate: Option<f64>,
}

impl Pacing {
    pub(super) fn new((min, max): (Option<usize>, Option<usize>), rate: Option<f64>) -> Self {
        let max = max.unwrap_or(5).max(1);
        Self {
            min: min.unwrap_or(3).clamp(1, max),
            max,
            rate: rate.filter(|&rate| rate.is_finite() && rate > 0.0),
        }
    }

    fn timed_wait(chunk: &str, rate: f64, cancel: &CancellationToken) -> BoxFuture<'static, bool> {
        let seconds = f64::from(usage::text_tokens(chunk)) / rate;
        let deadline = Duration::try_from_secs_f64(seconds)
            .ok()
            .and_then(|delay| tokio::time::Instant::now().checked_add(delay));
        let cancel = cancel.clone();
        Box::pin(async move {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => true,
                () = async {
                    if let Some(deadline) = deadline {
                        tokio::time::sleep_until(deadline).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => false,
            }
        })
    }

    fn chunk_units(self) -> usize {
        if self.min == self.max {
            self.min
        } else {
            rand::thread_rng().gen_range(self.min..=self.max)
        }
        .saturating_mul(4)
    }
}

enum Frame {
    Begin,
    Delta(String),
    End,
}

struct PendingChunk {
    text: String,
    timer: Option<BoxFuture<'static, bool>>,
}

struct ChunkCursor {
    offset: Option<usize>,
    ascii: bool,
}

impl ChunkCursor {
    fn next(&mut self, text: &str, pacing: Pacing) -> Option<String> {
        let start = self.offset.unwrap_or(0);
        if start == text.len() {
            // Pi emits one delta for an empty input block.
            return self.offset.replace(start).is_none().then(String::new);
        }
        let desired = pacing.chunk_units();
        let tail = &text[start..];
        let end = if self.ascii {
            desired.min(tail.len())
        } else {
            let mut units = 0usize;
            tail.char_indices()
                .find_map(|(index, ch)| {
                    units += ch.len_utf16();
                    // Keep a scalar intact when the UTF-16 boundary bisects it.
                    (units >= desired).then_some(index + ch.len_utf8())
                })
                .unwrap_or(tail.len())
        };
        self.offset = Some(start + end);
        Some(tail[..end].to_owned())
    }
}

struct Frames {
    index: usize,
    cursor: Option<ChunkCursor>,
    pacing: Pacing,
}

impl Frames {
    fn text(block: &AssistantContent) -> Option<&str> {
        match block {
            AssistantContent::Text { text, .. } => Some(text),
            AssistantContent::Thinking { thinking, .. } => Some(thinking),
            AssistantContent::ToolCall { tool_call } => Some(&tool_call.arguments),
            AssistantContent::RedactedThinking { .. } => None,
        }
    }

    fn next(&mut self, content: &[AssistantContent]) -> Option<Frame> {
        let block = content.get(self.index)?;
        if let Some(cursor) = self.cursor.as_mut() {
            if let Some(text) = Self::text(block)
                && let Some(delta) = cursor.next(text, self.pacing)
            {
                return Some(Frame::Delta(delta));
            }
            self.cursor = None;
            self.index += 1;
            return Some(Frame::End);
        }
        self.cursor = Some(ChunkCursor {
            offset: None,
            ascii: Self::text(block).is_some_and(str::is_ascii),
        });
        Some(Frame::Begin)
    }
}

struct Partial {
    message: AssistantMessage,
    arguments: ToolCallArgumentsStream,
    active_tool: Option<usize>,
}

impl Partial {
    fn snapshot(&self) -> crate::stream::ToolCallDeltaPartial {
        crate::stream::ToolCallDeltaPartial::with_arguments(
            self.message.clone(),
            self.active_tool
                .map(|index| (index, self.arguments.preview()))
                .into_iter()
                .collect(),
        )
    }

    fn start_block(block: &AssistantContent) -> AssistantContent {
        match block {
            AssistantContent::Text { .. } => faux_text(""),
            AssistantContent::Thinking { .. } => faux_thinking(""),
            AssistantContent::ToolCall { tool_call } => {
                let mut start = tool_call.clone();
                start.arguments = "{}".to_owned();
                start.arguments_error = None;
                start.signature = None;
                AssistantContent::ToolCall { tool_call: start }
            }
            AssistantContent::RedactedThinking { .. } => block.clone(),
        }
    }

    fn finish_block(partial: &mut AssistantContent, source: &AssistantContent) {
        match (partial, source) {
            (
                AssistantContent::Text { signature, .. },
                AssistantContent::Text {
                    signature: original,
                    ..
                },
            )
            | (
                AssistantContent::Thinking { signature, .. },
                AssistantContent::Thinking {
                    signature: original,
                    ..
                },
            ) => signature.clone_from(original),
            // Opaque blocks were copied at block start. Tool arguments need
            // their scripted value in place of the incremental JSON preview.
            (
                AssistantContent::RedactedThinking { .. },
                AssistantContent::RedactedThinking { .. },
            ) => {}
            (partial, source) => partial.clone_from(source),
        }
    }

    fn apply(&mut self, frame: Frame, content: &[AssistantContent]) -> AssistantStreamEvent {
        let content_index = match &frame {
            Frame::Begin => self.message.content.len(),
            Frame::Delta(_) | Frame::End => self.message.content.len() - 1,
        };
        match frame {
            Frame::Begin => {
                self.message
                    .content
                    .push(Self::start_block(&content[content_index]));
                let partial = self.message.clone();
                match &self.message.content[content_index] {
                    AssistantContent::Text { .. } => AssistantStreamEvent::TextStart {
                        content_index,
                        partial,
                    },
                    AssistantContent::Thinking { .. }
                    | AssistantContent::RedactedThinking { .. } => {
                        AssistantStreamEvent::ThinkingStart {
                            content_index,
                            partial,
                        }
                    }
                    AssistantContent::ToolCall { .. } => {
                        self.arguments = ToolCallArgumentsStream::new();
                        self.active_tool = Some(content_index);
                        AssistantStreamEvent::ToolCallStart {
                            content_index,
                            partial,
                        }
                    }
                }
            }
            Frame::Delta(delta) => match &mut self.message.content[content_index] {
                AssistantContent::Text { text, .. } => {
                    text.push_str(&delta);
                    AssistantStreamEvent::TextDelta {
                        content_index,
                        delta,
                        partial: self.message.clone(),
                    }
                }
                AssistantContent::Thinking { thinking, .. } => {
                    thinking.push_str(&delta);
                    AssistantStreamEvent::ThinkingDelta {
                        content_index,
                        delta,
                        partial: self.message.clone(),
                    }
                }
                AssistantContent::ToolCall { .. } => {
                    self.arguments.append(&delta);
                    self.arguments.update_preview();
                    AssistantStreamEvent::ToolCallDelta {
                        content_index,
                        delta,
                        partial: self.snapshot(),
                    }
                }
                AssistantContent::RedactedThinking { .. } => {
                    unreachable!("opaque blocks have no deltas")
                }
            },
            Frame::End => {
                self.active_tool = None;
                Self::finish_block(
                    &mut self.message.content[content_index],
                    &content[content_index],
                );
                let partial = self.message.clone();
                match &self.message.content[content_index] {
                    AssistantContent::Text { text, .. } => AssistantStreamEvent::TextEnd {
                        content_index,
                        content: text.clone(),
                        partial,
                    },
                    AssistantContent::Thinking { thinking, .. } => {
                        AssistantStreamEvent::ThinkingEnd {
                            content_index,
                            content: thinking.clone(),
                            partial,
                        }
                    }
                    AssistantContent::RedactedThinking { .. } => {
                        AssistantStreamEvent::ThinkingEnd {
                            content_index,
                            content: String::new(),
                            partial,
                        }
                    }
                    AssistantContent::ToolCall { tool_call } => AssistantStreamEvent::ToolCallEnd {
                        content_index,
                        tool_call: tool_call.clone(),
                        partial,
                    },
                }
            }
        }
    }
}

fn failure_message(error: &ProviderError, mut message: AssistantMessage) -> AssistantMessage {
    message.error_message.get_or_insert_with(|| match error {
        ProviderError::StreamError(summary) | ProviderError::Config(summary) => summary.to_string(),
        ProviderError::Cancelled => "Request was aborted".to_owned(),
        _ => error.to_string(),
    });
    message
}

fn failure(error: ProviderError, message: AssistantMessage) -> ProviderError {
    let message = failure_message(&error, message);
    error.with_partial(message).after_response()
}

pub(super) fn failed(error: ProviderError, message: AssistantMessage) -> EventStream {
    Box::pin(stream::iter([Err(failure(error, message))]))
}

pub(super) fn failed_after_start(
    error: ProviderError,
    mut message: AssistantMessage,
) -> EventStream {
    message.stop_reason = StopReason::Pending;
    let partial = failure_message(&error, message);
    Box::pin(stream::iter([
        Ok(AssistantStreamEvent::Start {
            partial: partial.clone(),
        }),
        Err(error.with_partial(partial).after_response()),
    ]))
}

fn terminal(message: AssistantMessage) -> Result<AssistantStreamEvent, ProviderError> {
    match message.stop_reason {
        StopReason::Pending => {
            let error = faux_error("Faux response ended without a stop reason");
            let mut empty = faux_assistant_message([]);
            empty.api = message.api;
            empty.provider = message.provider;
            empty.model = message.model;
            Err(failure(error, empty))
        }
        StopReason::Error => Err(failure(
            ProviderError::StreamError(ProviderErrorSummary::redacted()),
            message,
        )),
        StopReason::Aborted => Err(failure(ProviderError::Cancelled, message)),
        reason => Ok(AssistantStreamEvent::Done { reason, message }),
    }
}

pub(super) fn stream_response(
    mut message: AssistantMessage,
    pacing: Pacing,
    cancel: CancellationToken,
) -> EventStream {
    let content = std::mem::take(&mut message.content);
    let mut partial = message.clone();
    message.content = content;
    partial.stop_reason = StopReason::Pending;
    if cancel.is_cancelled() {
        partial.deferred = None;
        return failed(ProviderError::Cancelled, partial);
    }
    let mut frames = Frames {
        index: 0,
        cursor: None,
        pacing,
    };
    let partial = Partial {
        message: partial,
        arguments: ToolCallArgumentsStream::new(),
        active_tool: None,
    };
    let mut state = Some((partial, message));
    let mut started = false;
    let mut chunk: Option<PendingChunk> = None;
    Box::pin(stream::poll_fn(move |cx| {
        let Some((partial, message)) = state.as_mut() else {
            return Poll::Ready(None);
        };
        if !started {
            started = true;
            return Poll::Ready(Some(Ok(AssistantStreamEvent::Start {
                partial: partial.message.clone(),
            })));
        }
        let (frame, cancelled) = loop {
            if let Some(waiting) = chunk.as_mut() {
                let cancelled = match &mut waiting.timer {
                    Some(timer) => ready!(timer.as_mut().poll(cx)),
                    None => cancel.is_cancelled(),
                };
                break (Frame::Delta(chunk.take().unwrap().text), cancelled);
            }
            let Some(frame) = frames.next(&message.content) else {
                let (_, message) = state.take().unwrap();
                return Poll::Ready(Some(terminal(message)));
            };
            match frame {
                Frame::Delta(text) => {
                    let timer = match pacing.rate {
                        Some(_) if cancel.is_cancelled() => break (Frame::Delta(text), true),
                        Some(rate) => Some(Pacing::timed_wait(&text, rate, &cancel)),
                        None => None,
                    };
                    let unpaced = timer.is_none();
                    chunk = Some(PendingChunk { text, timer });
                    if unpaced {
                        // Pi checks cancellation after each unpaced chunk's
                        // turn. Wake this stream to check before publishing it.
                        cx.waker().wake_by_ref();
                        return Poll::Pending;
                    }
                }
                other => break (other, cancel.is_cancelled()),
            }
        };
        if cancelled {
            let (mut partial, _) = state.take().unwrap();
            partial.message.error_message = None;
            partial.message.deferred = None;
            partial.message.timestamp_ms = crate::time::now_ms();
            return Poll::Ready(Some(Err(failure(
                ProviderError::Cancelled,
                partial.snapshot().into_message(),
            ))));
        }
        Poll::Ready(Some(Ok(partial.apply(frame, &message.content))))
    }))
}
