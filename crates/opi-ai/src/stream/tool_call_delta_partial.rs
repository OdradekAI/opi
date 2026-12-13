use std::ops::Deref;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

use crate::message::{AssistantContent, AssistantMessage};
#[cfg(any(
    feature = "provider-anthropic",
    feature = "provider-bedrock",
    feature = "provider-openai-responses-shared"
))]
use crate::streaming_json::text::DraftText;
use crate::streaming_json::{ArgumentPreview, MappedPreview, StringFieldTransform};
#[cfg(feature = "provider-openai-responses-shared")]
use {crate::streaming_json::DecodedStringField, std::sync::Arc};

/// The immutable assistant message when a tool argument delta was delivered.
///
/// Borrow it as an [`AssistantMessage`] with [`AsRef::as_ref`] or field access.
/// Argument prefixes are materialized on first read. Cloning or dropping a
/// snapshot does not require materializing it. Serialization writes the same
/// message shape as other streaming partials, and accepts historical events.
pub struct ToolCallDeltaPartial {
    message: AssistantMessage,
    arguments: Vec<(usize, ArgumentPreview)>,
    materialized: OnceLock<Box<AssistantMessage>>,
}

impl ToolCallDeltaPartial {
    pub(crate) fn with_arguments(
        message: AssistantMessage,
        arguments: Vec<(usize, ArgumentPreview)>,
    ) -> Self {
        Self {
            message,
            arguments,
            materialized: OnceLock::new(),
        }
    }

    /// Capture the raw prefix after the producer has appended this delta to
    /// the message. The producer keeps using its own mutable buffer.
    #[cfg(any(
        feature = "provider-anthropic",
        feature = "provider-bedrock",
        feature = "provider-openai-responses-shared"
    ))]
    pub(crate) fn from_append(
        message: &mut AssistantMessage,
        index: usize,
        text: &mut DraftText,
        delta: &str,
    ) -> Self {
        let Some(AssistantContent::ToolCall { tool_call }) = message.content.get_mut(index) else {
            return message.clone().into();
        };
        let owned = std::mem::take(&mut tool_call.arguments);
        if text.len() + delta.len() == owned.len() {
            text.append(delta);
        } else {
            *text = DraftText::default();
            text.append(&owned);
        }
        let snapshot = Self::with_arguments(
            message.clone(),
            vec![(index, ArgumentPreview::Raw(text.prefix(), ""))],
        );
        let AssistantContent::ToolCall { tool_call } = &mut message.content[index] else {
            unreachable!("the producer's tool block was just read");
        };
        tool_call.arguments = owned;
        snapshot
    }

    /// Capture all streamed argument prefixes without copying sibling tools'
    /// accumulated text into each event.
    #[cfg(feature = "provider-openai-responses-shared")]
    pub(crate) fn from_drafts<'a>(
        message: &mut AssistantMessage,
        drafts: impl Iterator<
            Item = (
                usize,
                &'a mut DraftText,
                &'static str,
                Option<Arc<DecodedStringField>>,
            ),
        >,
    ) -> Self {
        let mut taken = Vec::new();
        let mut previews = Vec::new();
        for (index, draft, suffix, field) in drafts {
            let Some(AssistantContent::ToolCall { tool_call }) = message.content.get_mut(index)
            else {
                continue;
            };
            let raw = tool_call
                .arguments
                .strip_suffix(suffix)
                .expect("the tool preview has its suffix");
            if raw.is_empty() {
                continue;
            }
            if draft.len() != raw.len() {
                *draft = DraftText::default();
                draft.append(raw);
            }
            taken.push((index, std::mem::take(&mut tool_call.arguments)));
            let prefix = draft.prefix();
            let preview = match field {
                Some(field) => ArgumentPreview::StringObject(prefix, suffix, field),
                None => ArgumentPreview::Raw(prefix, suffix),
            };
            previews.push((index, preview));
        }
        let snapshot = Self::with_arguments(message.clone(), previews);
        for (index, raw) in taken {
            let AssistantContent::ToolCall { tool_call } = &mut message.content[index] else {
                unreachable!("the producer's tool block was just read");
            };
            tool_call.arguments = raw;
        }
        snapshot
    }

    fn apply(message: &mut AssistantMessage, arguments: &[(usize, ArgumentPreview)]) {
        for (index, snapshot) in arguments {
            if let Some(AssistantContent::ToolCall { tool_call }) = message.content.get_mut(*index)
            {
                tool_call.arguments = snapshot.materialize();
            }
        }
    }

    /// Take the event-time message, materializing argument prefixes as needed.
    pub fn into_message(mut self) -> AssistantMessage {
        if let Some(message) = self.materialized.into_inner() {
            return *message;
        }
        Self::apply(&mut self.message, &self.arguments);
        self.message
    }

    /// Give this snapshot an independent mutable message. Any shared argument
    /// prefixes are materialized before the caller edits them.
    pub fn make_mut(&mut self) -> &mut AssistantMessage {
        if !self.arguments.is_empty() {
            if let Some(message) = self.materialized.take() {
                self.message = *message;
            } else {
                Self::apply(&mut self.message, &self.arguments);
            }
            self.arguments.clear();
        }
        &mut self.message
    }

    pub(super) fn set_projection(&mut self, facts: &crate::types::transcript::ProjectionFacts) {
        self.message.projection = Some(facts.clone());
        if let Some(message) = self.materialized.get_mut() {
            message.projection = Some(facts.clone());
        }
    }

    /// Copy an already materialized message into this snapshot, reusing its
    /// buffers where possible. A previous deferred preview is discarded.
    pub fn replace_with_message(&mut self, message: &AssistantMessage) {
        self.materialized.take();
        self.arguments.clear();
        self.message.update_progress_from(message);
    }
}

impl From<AssistantMessage> for ToolCallDeltaPartial {
    fn from(message: AssistantMessage) -> Self {
        Self::with_arguments(message, Vec::new())
    }
}

/// Transform the tool arguments in a stream of snapshots. The transform must
/// return the same result for identical argument text. An unchanged shared
/// preview at the same content index reuses its previous transformed text.
pub struct ToolCallArgumentMapper<F> {
    transform: F,
    string_field_transform: Option<StringFieldTransform>,
    previous: Vec<Option<MappedArgument>>,
}

struct MappedArgument {
    preview: ArgumentPreview,
    mapped: MappedPreview,
}

impl<F: FnMut(&str) -> String> ToolCallArgumentMapper<F> {
    /// Create a mapper for one assistant response.
    pub fn new(transform: F) -> Self {
        Self {
            transform,
            string_field_transform: None,
            previous: Vec::new(),
        }
    }

    /// Transform a trusted single-string object's decoded field. The third
    /// argument is the byte length of a verified, previously accepted prefix
    /// for this key, or zero if none is known. Return `None` to preserve the
    /// original encoding, or a replacement field value. Other argument shapes
    /// use the transform supplied to [`Self::new`].
    pub fn with_string_field_transform(mut self, transform: StringFieldTransform) -> Self {
        self.string_field_transform = Some(transform);
        self.previous.clear();
        self
    }

    /// Return an independent message with every tool's arguments transformed.
    pub fn map(&mut self, partial: &ToolCallDeltaPartial) -> AssistantMessage {
        let mut message = partial.message.clone();
        self.map_arguments(partial, &mut message);
        message
    }

    /// Overwrite a message you own with the transformed event-time snapshot.
    /// Reuse the destination's buffers when reading a series of updates.
    pub fn map_into(&mut self, partial: &ToolCallDeltaPartial, message: &mut AssistantMessage) {
        message.update_progress_from(&partial.message);
        self.map_arguments(partial, message);
    }

    fn map_arguments(&mut self, partial: &ToolCallDeltaPartial, message: &mut AssistantMessage) {
        let mut previews = vec![None; message.content.len()];
        for (index, preview) in &partial.arguments {
            if let Some(slot) = previews.get_mut(*index) {
                *slot = Some(preview);
            }
        }
        self.previous.resize_with(previews.len(), || None);
        for (index, (content, preview)) in message.content.iter_mut().zip(previews).enumerate() {
            if let AssistantContent::ToolCall { tool_call } = content {
                match self.transform_argument(index, &tool_call.arguments, preview) {
                    std::borrow::Cow::Borrowed(text) => text.clone_into(&mut tool_call.arguments),
                    std::borrow::Cow::Owned(text) => tool_call.arguments = text,
                }
            } else {
                self.previous[index] = None;
            }
        }
    }

    /// Read only the transformed arguments of the tool at `index` at event
    /// time. Other content slots and the complete message stay unmaterialized.
    pub fn map_argument<'a>(
        &'a mut self,
        partial: &ToolCallDeltaPartial,
        index: usize,
    ) -> Option<std::borrow::Cow<'a, str>> {
        let AssistantContent::ToolCall { tool_call } = partial.message.content.get(index)? else {
            return None;
        };
        if self.previous.len() <= index {
            self.previous.resize_with(index + 1, || None);
        }
        let preview = partial
            .arguments
            .iter()
            .find(|(slot, _)| *slot == index)
            .map(|(_, preview)| preview);
        Some(self.transform_argument(index, &tool_call.arguments, preview))
    }

    fn transform_argument(
        &mut self,
        index: usize,
        text: &str,
        preview: Option<&ArgumentPreview>,
    ) -> std::borrow::Cow<'_, str> {
        let previous = &mut self.previous[index];
        let Some(preview) = preview else {
            *previous = None;
            return std::borrow::Cow::Owned((self.transform)(text));
        };
        if !previous
            .as_ref()
            .is_some_and(|old| old.preview.same_snapshot(preview))
        {
            let (old_preview, mut mapped) = match previous.take() {
                Some(old) => (Some(old.preview), old.mapped),
                None => (None, MappedPreview::default()),
            };
            mapped.update(
                preview,
                old_preview.as_ref(),
                &mut self.transform,
                self.string_field_transform,
            );
            *previous = Some(MappedArgument {
                preview: preview.clone(),
                mapped,
            });
        }
        std::borrow::Cow::Borrowed(&previous.as_ref().expect("mapped preview").mapped.text)
    }
}

impl AsRef<AssistantMessage> for ToolCallDeltaPartial {
    fn as_ref(&self) -> &AssistantMessage {
        if self.arguments.is_empty() {
            return &self.message;
        }
        self.materialized.get_or_init(|| {
            let mut message = self.message.clone();
            Self::apply(&mut message, &self.arguments);
            Box::new(message)
        })
    }
}

impl Deref for ToolCallDeltaPartial {
    type Target = AssistantMessage;

    fn deref(&self) -> &Self::Target {
        self.as_ref()
    }
}

impl Clone for ToolCallDeltaPartial {
    fn clone(&self) -> Self {
        Self::with_arguments(self.message.clone(), self.arguments.clone())
    }
}

impl PartialEq for ToolCallDeltaPartial {
    fn eq(&self, other: &Self) -> bool {
        self.as_ref() == other.as_ref()
    }
}

impl std::fmt::Debug for ToolCallDeltaPartial {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.as_ref().fmt(f)
    }
}

impl Serialize for ToolCallDeltaPartial {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.as_ref().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ToolCallDeltaPartial {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        AssistantMessage::deserialize(deserializer).map(Self::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream::{AssistantStreamEvent, ChatStream};
    use crate::test_support::faux::{faux_assistant_message, faux_tool_call};
    use crate::{provider::ProviderError, streaming_json::ToolCallArgumentsStream};

    #[test]
    fn argument_mapper_transforms_only_new_immutable_previews() {
        let message = faux_assistant_message([
            faux_tool_call("one", serde_json::Map::new(), Some("one".into())),
            faux_tool_call("two", serde_json::Map::new(), Some("two".into())),
        ]);
        let mut first = ToolCallArgumentsStream::new();
        let mut second = ToolCallArgumentsStream::new();
        first.append(r#"{"value":"one"}"#);
        first.update_preview();
        second.append(r#"{"value":"two"}"#);
        second.update_preview();
        let before = ToolCallDeltaPartial::with_arguments(
            message.clone(),
            vec![(0, first.preview()), (1, second.preview())],
        );
        second.replace(r#"{"value":"new"}"#);
        second.update_preview();
        let after = ToolCallDeltaPartial::with_arguments(
            message.clone(),
            vec![(0, first.preview()), (1, second.preview())],
        );
        let mut calls = Vec::new();
        let mut mapper = ToolCallArgumentMapper::new(|args: &str| {
            calls.push(args.to_owned());
            args.to_owned()
        });
        let mut mapped = mapper.map(&before);
        assert_eq!(mapped, *before);
        mapper.map_into(&after, &mut mapped);
        assert_eq!(mapped, *after);
        assert_eq!(arguments(&before), r#"{"value":"one"}"#);
        assert_eq!(
            calls,
            [
                r#"{"value":"one"}"#,
                r#"{"value":"two"}"#,
                r#"{"value":"new"}"#
            ]
        );
    }

    #[cfg(feature = "provider-openai-responses-shared")]
    #[test]
    fn argument_mapper_distinguishes_raw_growth_replacement_and_suffix() {
        let message = faux_assistant_message([faux_tool_call(
            "grammar",
            serde_json::Map::new(),
            Some("fixture".into()),
        )]);
        let mut draft = DraftText::default();
        draft.append(r#"{"input":"é"#);
        let before = draft.prefix();
        draft.append("🙂");
        let grown = draft.prefix();
        let shorter = before.clone();
        let mut replacement = DraftText::default();
        replacement.append(r#"{"input":"à🙃"#);
        assert_eq!(draft.len(), replacement.len());

        let mut count = 0;
        let mut mapper = ToolCallArgumentMapper::new(|args: &str| {
            count += 1;
            args.to_owned()
        });
        for (prefix, suffix) in [
            (before.clone(), "\"}"),
            (before, "\"}"),
            (grown.clone(), "\"}"),
            (grown.clone(), ""),
            (shorter, "\"}"),
            (grown, "\"}"),
            (replacement.prefix(), "\"}"),
        ] {
            let partial = ToolCallDeltaPartial::with_arguments(
                message.clone(),
                vec![(0, ArgumentPreview::Raw(prefix, suffix))],
            );
            assert_eq!(mapper.map(&partial), *partial);
        }
        let eager = ToolCallDeltaPartial::from(message);
        assert_eq!(mapper.map(&eager), *eager);
        assert_eq!(count, 7);
    }

    #[cfg(feature = "provider-openai-responses-shared")]
    #[test]
    fn argument_mapper_resumes_original_text_after_a_replaced_field() {
        let mut encoded = DraftText::default();
        let mut decoded = DraftText::default();
        encoded.append(r#"{"input":""#);
        let mut mapper = ToolCallArgumentMapper::new(|_: &str| panic!("expected trusted input"))
            .with_string_field_transform(|_, text, _| {
                text.ends_with('!').then(|| "[REDACTED]".to_owned())
            });
        let mut message = draft();
        let mut retained = Vec::new();
        for (delta, expected) in [
            ("é", r#"{"input":"é"}"#),
            ("!", r#"{"input":"[REDACTED]"}"#),
            ("🙂", r#"{"input":"é!🙂"}"#),
            (" ", r#"{"input":"é!🙂 "}"#),
        ] {
            encoded.append(delta);
            decoded.append(delta);
            let preview = ArgumentPreview::StringObject(
                encoded.prefix(),
                "\"}",
                Arc::new(DecodedStringField {
                    key: "input".into(),
                    value: decoded.prefix(),
                }),
            );
            let partial = ToolCallDeltaPartial::with_arguments(draft(), vec![(0, preview)]);
            mapper.map_into(&partial, &mut message);
            assert_eq!(arguments(&message), expected);
            retained.push((message.clone(), expected));
        }
        for (message, expected) in retained {
            assert_eq!(arguments(&message), expected);
        }
    }

    fn draft() -> AssistantMessage {
        faux_assistant_message([faux_tool_call(
            "write",
            Default::default(),
            Some("call".into()),
        )])
    }

    fn arguments(message: &AssistantMessage) -> &str {
        let AssistantContent::ToolCall { tool_call } = &message.content[0] else {
            panic!("missing tool call");
        };
        &tool_call.arguments
    }

    #[tokio::test]
    async fn unread_tool_preview_survives_source_failure() {
        let mut parser = ToolCallArgumentsStream::new();
        parser.append(r#"{"content":"first"#);
        parser.update_preview();
        let message = draft();
        let early =
            ToolCallDeltaPartial::with_arguments(message.clone(), vec![(0, parser.preview())]);
        parser.append(r#" then more"#);
        parser.update_preview();
        let latest = ToolCallDeltaPartial::with_arguments(message, vec![(0, parser.preview())]);
        let delta = AssistantStreamEvent::ToolCallDelta {
            content_index: 0,
            delta: " then more".into(),
            partial: latest,
        };
        drop(parser);
        let mut stream = ChatStream::new(Box::pin(futures_util::stream::iter([
            Ok(delta),
            Err(ProviderError::Cancelled),
        ])));
        let item = futures_util::StreamExt::next(&mut stream)
            .await
            .unwrap()
            .unwrap();
        let AssistantStreamEvent::ToolCallDelta { partial, .. } = item else {
            panic!("missing tool argument delta");
        };
        assert!(partial.materialized.get().is_none());
        let failure = stream.result().await.unwrap_err();
        assert_eq!(
            arguments(failure.message()),
            r#"{"content":"first then more"}"#
        );
        assert!(partial.materialized.get().is_none());
        assert_eq!(arguments(early.as_ref()), r#"{"content":"first"}"#);
    }

    #[tokio::test]
    async fn abort_retains_the_latest_unread_tool_preview() {
        use futures_util::StreamExt as _;

        let mut parser = ToolCallArgumentsStream::new();
        let (reached_tail, tail_polled) = tokio::sync::oneshot::channel();
        let deltas = [r#"{"content":"first"#, " then more"].map(|delta| {
            parser.append(delta);
            parser.update_preview();
            Ok(AssistantStreamEvent::ToolCallDelta {
                content_index: 0,
                delta: delta.into(),
                partial: ToolCallDeltaPartial::with_arguments(draft(), vec![(0, parser.preview())]),
            })
        });
        drop(parser);
        let source = futures_util::stream::iter(deltas).chain(futures_util::stream::once(async {
            reached_tail.send(()).unwrap();
            std::future::pending().await
        }));
        let mut started = ChatStream::new(Box::pin(source)).start();
        tokio::time::timeout(std::time::Duration::from_secs(5), tail_polled)
            .await
            .unwrap()
            .unwrap();

        let failure = started.abort().await.unwrap_err();
        assert!(matches!(failure.cause(), ProviderError::Cancelled));
        assert_eq!(
            arguments(failure.message()),
            r#"{"content":"first then more"}"#
        );
        assert!(started.next().await.is_none());
    }

    #[tokio::test]
    async fn terminal_releases_the_unread_tool_preview_before_source_eof() {
        use futures_util::StreamExt as _;

        let mut parser = ToolCallArgumentsStream::new();
        parser.append(r#"{"content":"prefix"#);
        parser.update_preview();
        let preview = parser.preview();
        let ArgumentPreview::Json(root) = &preview else {
            panic!("expected parsed argument preview");
        };
        let snapshot = std::sync::Arc::downgrade(root);
        drop(parser);

        let delta = AssistantStreamEvent::ToolCallDelta {
            content_index: 0,
            delta: "prefix".into(),
            partial: ToolCallDeltaPartial::with_arguments(draft(), vec![(0, preview)]),
        };
        let mut message = draft();
        message.stop_reason = crate::stream::StopReason::ToolUse;
        let terminal = AssistantStreamEvent::Done {
            reason: message.stop_reason,
            message,
        };
        let source = futures_util::stream::iter([Ok(delta), Ok(terminal)])
            .chain(futures_util::stream::pending());
        let mut stream = ChatStream::new(Box::pin(source));
        assert!(matches!(
            stream.next().await,
            Some(Ok(AssistantStreamEvent::ToolCallDelta { .. }))
        ));
        assert!(snapshot.upgrade().is_some());
        assert!(matches!(
            stream.next().await,
            Some(Ok(AssistantStreamEvent::Done { .. }))
        ));
        assert!(snapshot.upgrade().is_none());
    }

    #[test]
    fn long_argument_previews_release_after_the_parser_and_snapshots_drop() {
        let input = format!(r#"{{"content":"{}"}}"#, "x".repeat(250_000));
        let mut parser = ToolCallArgumentsStream::new();
        let total = input.len().div_ceil(32);
        let mut retained = Vec::new();
        let mut witnesses = Vec::new();
        for (index, raw) in input.as_bytes().chunks(32).enumerate() {
            parser.append(std::str::from_utf8(raw).unwrap());
            parser.update_preview();
            if [1, total / 2, total - 1].contains(&index) {
                let preview = parser.preview();
                let ArgumentPreview::Json(root) = &preview else {
                    panic!("expected the shared JSON preview");
                };
                witnesses.push(std::sync::Arc::downgrade(root));
                retained.push(ToolCallDeltaPartial::with_arguments(
                    draft(),
                    vec![(0, preview)],
                ));
            }
        }
        drop(parser);
        assert!(witnesses.iter().all(|root| root.strong_count() > 0));
        assert_eq!(arguments(retained.last().unwrap()), input);
        assert!(arguments(&retained[0]).len() < arguments(&retained[1]).len());
        drop(retained);
        assert!(witnesses.iter().all(|root| root.upgrade().is_none()));
    }

    #[test]
    fn tool_preview_serializes_like_an_owned_historical_event() {
        let mut parser = ToolCallArgumentsStream::new();
        let prefix = format!("{{\"content\":\"{}😀", "s".repeat(4095));
        parser.append(&prefix);
        parser.update_preview();
        let partial = ToolCallDeltaPartial::with_arguments(draft(), vec![(0, parser.preview())]);
        let event = AssistantStreamEvent::ToolCallDelta {
            content_index: 0,
            delta: "😀".into(),
            partial,
        };
        parser.append("more");
        drop(parser);
        let encoded = serde_json::to_value(&event).unwrap();
        let expected: AssistantMessage =
            serde_json::from_value(encoded["partial"].clone()).unwrap();
        assert_eq!(arguments(&expected), prefix + "\"}");
        let decoded: AssistantStreamEvent = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, event);
        let mut edited = decoded.clone();
        if let AssistantStreamEvent::ToolCallDelta { partial, .. } = &mut edited {
            partial.make_mut().content.clear();
        }
        assert_ne!(edited, decoded);
    }
}
