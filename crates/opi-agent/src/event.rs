//! Agent event protocol (S7.4).

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, LazyLock, Mutex, Weak};

use opi_ai::message::{AssistantContent, AssistantMessage, Message};
use opi_ai::stream::{AssistantStreamEvent, ToolCallArgumentMapper, ToolCallDeltaPartial};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::diagnostic::{
    RedactionMode, redact_public_value, redact_public_value_in_place, redact_text,
    should_redact_public_field,
};
use crate::message::AgentMessage;
use crate::session_event::{CompactionReason, CompactionResult};
use crate::streaming_proxy::SecretRedactor;
use crate::tool::ToolDiagnostic;

/// Callback type for emitting agent events to subscribers.
pub type AgentEventSink = Box<dyn Fn(AgentEvent) + Send + Sync>;

type EventDelivery = Pin<Box<dyn Future<Output = ()> + Send>>;
pub(crate) type OwnedEventDelivery = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;
type EventSubscriber = Box<dyn Fn(&AgentEvent) + Send + Sync>;
type AsyncSubscriber =
    Box<dyn Fn(Arc<AgentEvent>, CancellationToken) -> EventDelivery + Send + Sync>;

/// A borrowed public event for consumers that only read the active tool's
/// argument preview. The string is the complete redacted value at this event.
#[derive(Clone, Copy)]
pub enum AgentEventView<'a> {
    /// Lifecycle, message or execution event, with the normal public redaction.
    Event(&'a AgentEvent),
    /// The active tool slot. Malformed stream events can lack that slot.
    ToolCallDelta {
        content_index: usize,
        arguments: Option<&'a str>,
    },
}

impl<'a> AgentEventView<'a> {
    fn from_public_event(event: &'a AgentEvent) -> Self {
        if let AgentEvent::MessageUpdate {
            assistant_event, ..
        } = event
            && let AssistantStreamEvent::ToolCallDelta {
                content_index,
                partial,
                ..
            } = assistant_event.as_ref()
        {
            let arguments = match partial.content.get(*content_index) {
                Some(AssistantContent::ToolCall { tool_call }) => {
                    Some(tool_call.arguments.as_str())
                }
                _ => None,
            };
            return Self::ToolCallDelta {
                content_index: *content_index,
                arguments,
            };
        }
        Self::Event(event)
    }
}

type PreviewSubscriber = Box<dyn Fn(AgentEventView<'_>) + Send + Sync>;

enum Subscriber {
    Sync {
        callback: EventSubscriber,
        tool_deltas: bool,
    },
    Async(AsyncSubscriber),
    Preview(PreviewSubscriber),
}

/// An Agent listener registration. It stays active until explicitly removed
/// or the Agent is dropped.
pub struct AgentSubscription {
    fanout: Weak<PublicEventFanout>,
    subscriber: Weak<Subscriber>,
}

impl AgentSubscription {
    /// Remove the listener from future event deliveries. A delivery already
    /// in progress uses the registration snapshot taken when it started.
    pub fn unsubscribe(self) {
        if let (Some(fanout), Some(subscriber)) = (self.fanout.upgrade(), self.subscriber.upgrade())
        {
            fanout
                .subscribers
                .lock()
                .unwrap()
                .retain(|registered| !Arc::ptr_eq(registered, &subscriber));
        }
    }
}

#[derive(Default)]
pub(crate) struct PublicEventFanout {
    subscribers: Mutex<Vec<Arc<Subscriber>>>,
}

impl PublicEventFanout {
    fn register(self: &Arc<Self>, subscriber: Subscriber) -> AgentSubscription {
        let subscriber = Arc::new(subscriber);
        let registration = AgentSubscription {
            fanout: Arc::downgrade(self),
            subscriber: Arc::downgrade(&subscriber),
        };
        self.subscribers.lock().unwrap().push(subscriber);
        registration
    }

    pub(crate) fn subscribe(
        self: &Arc<Self>,
        callback: EventSubscriber,
        tool_deltas: bool,
    ) -> AgentSubscription {
        self.register(Subscriber::Sync {
            callback,
            tool_deltas,
        })
    }

    pub(crate) fn subscribe_previews(
        self: &Arc<Self>,
        callback: PreviewSubscriber,
    ) -> AgentSubscription {
        self.register(Subscriber::Preview(callback))
    }

    pub(crate) fn subscribe_async<F, Fut>(self: &Arc<Self>, subscriber: F) -> AgentSubscription
    where
        F: Fn(Arc<AgentEvent>, CancellationToken) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        self.register(Subscriber::Async(Box::new(move |event, cancel| {
            Box::pin(subscriber(event, cancel))
        })))
    }

    async fn emit_with(
        &self,
        cancel: &CancellationToken,
        tool_delta: bool,
        make_public: impl FnOnce() -> AgentEvent,
    ) -> Option<Arc<AgentEvent>> {
        Self::emit_to(self.snapshot(tool_delta), cancel, make_public).await
    }

    async fn emit_to(
        subscribers: Vec<Arc<Subscriber>>,
        cancel: &CancellationToken,
        make_public: impl FnOnce() -> AgentEvent,
    ) -> Option<Arc<AgentEvent>> {
        if subscribers.is_empty() {
            return None;
        }
        let event = Arc::new(make_public());
        for subscriber in subscribers {
            match subscriber.as_ref() {
                Subscriber::Sync { callback, .. } => callback(&event),
                Subscriber::Preview(callback) => {
                    callback(AgentEventView::from_public_event(event.as_ref()))
                }
                Subscriber::Async(subscriber) => subscriber(event.clone(), cancel.clone()).await,
            }
        }
        Some(event)
    }

    pub(crate) fn emit_sync(&self, event: AgentEvent) {
        let subscribers = self.snapshot(event.is_tool_delta());
        let public = std::cell::OnceCell::new();
        for subscriber in subscribers {
            match subscriber.as_ref() {
                Subscriber::Sync { callback, .. } => {
                    callback(public.get_or_init(|| event.redacted_for_public()))
                }
                Subscriber::Preview(callback) => callback(AgentEventView::from_public_event(
                    public.get_or_init(|| event.redacted_for_public()),
                )),
                Subscriber::Async(_) => {}
            }
        }
    }

    fn snapshot(&self, tool_delta: bool) -> Vec<Arc<Subscriber>> {
        self.subscribers
            .lock()
            .unwrap()
            .iter()
            .filter(|subscriber| {
                !tool_delta
                    || !matches!(
                        subscriber.as_ref(),
                        Subscriber::Sync {
                            tool_deltas: false,
                            ..
                        }
                    )
            })
            .cloned()
            .collect()
    }
}

/// The stateful Agent can await subscribers without changing the low-level
/// observer contract. Both routes apply public redaction at their boundary.
enum Delivery {
    Observer(AgentEventSink),
    Subscribers {
        fanout: Arc<PublicEventFanout>,
        cancel: CancellationToken,
    },
}

struct PublicToolUpdates {
    arguments: ToolCallArgumentMapper<fn(&str) -> String>,
    spare: Option<AgentEvent>,
}

impl Default for PublicToolUpdates {
    fn default() -> Self {
        Self {
            arguments: ToolCallArgumentMapper::new(redact_tool_arguments as fn(&str) -> String)
                .with_string_field_transform(crate::diagnostic::redact_growing_string),
            spare: None,
        }
    }
}

impl PublicToolUpdates {
    fn event(&mut self, index: usize, partial: &ToolCallDeltaPartial) -> AgentEvent {
        if let Some(mut spare) = self.spare.take() {
            let AgentEvent::MessageUpdate {
                message: AgentMessage::Llm(Message::Assistant(message)),
                assistant_event,
            } = &mut spare
            else {
                unreachable!("only public tool deltas are recycled")
            };
            let AssistantStreamEvent::ToolCallDelta {
                content_index,
                partial: view,
                ..
            } = assistant_event.as_mut()
            else {
                unreachable!("only public tool deltas are recycled")
            };
            self.arguments.map_into(partial, message);
            redact_tool_update(message);
            *content_index = index;
            view.replace_with_message(message);
            return spare;
        }

        let mut message = self.arguments.map(partial);
        redact_tool_update(&mut message);
        let assistant_event = AssistantStreamEvent::ToolCallDelta {
            content_index: index,
            delta: "[REDACTED]".to_owned(),
            partial: message.clone().into(),
        };
        AgentEvent::MessageUpdate {
            message: AgentMessage::Llm(Message::Assistant(message)),
            assistant_event: Box::new(assistant_event),
        }
    }
}

pub(crate) struct LoopEventSink {
    delivery: Delivery,
    new_messages: Mutex<Vec<AgentMessage>>,
    tool_updates: Mutex<PublicToolUpdates>,
}

impl LoopEventSink {
    pub(crate) fn observer(observer: AgentEventSink) -> Self {
        Self {
            delivery: Delivery::Observer(observer),
            new_messages: Mutex::default(),
            tool_updates: Mutex::default(),
        }
    }

    pub(crate) fn subscribers(fanout: Arc<PublicEventFanout>, cancel: CancellationToken) -> Self {
        Self {
            delivery: Delivery::Subscribers { fanout, cancel },
            new_messages: Mutex::default(),
            tool_updates: Mutex::default(),
        }
    }

    pub(crate) async fn emit(&self, event: AgentEvent) {
        if let AgentEvent::MessageEnd { message } = &event {
            self.new_messages.lock().unwrap().push(message.clone());
            if matches!(
                message,
                AgentMessage::Llm(opi_ai::message::Message::Assistant(_))
            ) {
                *self.tool_updates.lock().unwrap() = PublicToolUpdates::default();
            }
        }
        drop(
            self.deliver(event.is_tool_delta(), || event.redacted_for_public())
                .await,
        );
    }

    /// Start an owned delivery for an event that has already reached its
    /// completion boundary. Parallel tool execution uses this to keep
    /// collecting other tool results while an async subscriber finishes the
    /// current completion event. The event remains serialized through the
    /// caller's delivery queue, so subscriber order is unchanged.
    pub(crate) fn start_owned_delivery(&self, event: AgentEvent) -> Option<OwnedEventDelivery> {
        match &self.delivery {
            Delivery::Observer(observer) => {
                observer(event.redacted_for_public());
                None
            }
            Delivery::Subscribers { fanout, cancel } => {
                let subscribers = fanout.snapshot(event.is_tool_delta());
                if subscribers.is_empty() {
                    return None;
                }
                let cancel = cancel.clone();
                Some(Box::pin(async move {
                    // Same public boundary as `emit` and `emit_sync`: a tool result
                    // read by a tool must not reach JSON/NDJSON/RPC subscribers
                    // byte-for-byte.
                    let _ = PublicEventFanout::emit_to(subscribers, &cancel, || {
                        event.redacted_for_public()
                    })
                    .await;
                }))
            }
        }
    }

    /// Both views in a loop-produced tool update come from the same immutable
    /// snapshot. Reuse buffers only after every subscriber has released it.
    pub(crate) async fn emit_tool_delta(&self, event: &AssistantStreamEvent) {
        let AssistantStreamEvent::ToolCallDelta {
            content_index,
            partial,
            ..
        } = event
        else {
            unreachable!("tool delta delivery receives a tool delta");
        };
        let Delivery::Subscribers { fanout, cancel } = &self.delivery else {
            self.deliver(true, || {
                self.tool_updates
                    .lock()
                    .unwrap()
                    .event(*content_index, partial)
            })
            .await;
            return;
        };
        let subscribers = fanout.snapshot(true);
        if subscribers.is_empty() {
            return;
        }
        // Mixed listeners share the full event and its public redaction. For
        // preview-only listeners, borrow one mapped slot outside the mutex.
        if subscribers
            .iter()
            .all(|s| matches!(s.as_ref(), Subscriber::Preview(_)))
        {
            let mut updates = std::mem::take(&mut *self.tool_updates.lock().unwrap());
            let arguments = updates.arguments.map_argument(partial, *content_index);
            let view = AgentEventView::ToolCallDelta {
                content_index: *content_index,
                arguments: arguments.as_deref(),
            };
            for subscriber in &subscribers {
                if let Subscriber::Preview(callback) = subscriber.as_ref() {
                    callback(view);
                }
            }
            *self.tool_updates.lock().unwrap() = updates;
            return;
        }
        let delivered = PublicEventFanout::emit_to(subscribers, cancel, || {
            self.tool_updates
                .lock()
                .unwrap()
                .event(*content_index, partial)
        })
        .await;
        if let Some(event) = delivered.and_then(|event| Arc::try_unwrap(event).ok()) {
            self.tool_updates.lock().unwrap().spare = Some(event);
        }
    }

    async fn deliver(
        &self,
        tool_delta: bool,
        make_public: impl FnOnce() -> AgentEvent,
    ) -> Option<Arc<AgentEvent>> {
        match &self.delivery {
            Delivery::Observer(observer) => {
                observer(make_public());
                None
            }
            Delivery::Subscribers { fanout, cancel } => {
                fanout.emit_with(cancel, tool_delta, make_public).await
            }
        }
    }

    /// A complete input or result has no incremental update.
    pub(crate) async fn emit_message(&self, message: AgentMessage) {
        self.emit(AgentEvent::MessageStart {
            message: message.clone(),
        })
        .await;
        self.emit(AgentEvent::MessageEnd { message }).await;
    }

    pub(crate) async fn finish(&self, context: &[AgentMessage]) {
        let new_messages = std::mem::take(&mut *self.new_messages.lock().unwrap());
        self.emit(AgentEvent::AgentEnd {
            messages: context.to_vec(),
            new_messages,
        })
        .await;
    }
}

#[cfg(test)]
mod fanout_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn pending_tool_objects_still_redact_before_delivery() {
        assert_eq!(
            redact_tool_arguments(r#" {"api_key":"fixture-secret", "value":"pending"#),
            r#""[REDACTED]""#
        );
        assert_eq!(
            redact_tool_arguments(r#"{"nested":{"api_key":"fixture-secret"}"#),
            r#""[REDACTED]""#
        );
        let complete = " \t{\"api_key\":\"fixture-secret\",\"value\":\"ready\"}\r\n";
        let actual: serde_json::Value =
            serde_json::from_str(&redact_tool_arguments(complete)).unwrap();
        assert_eq!(
            actual,
            serde_json::json!({"api_key":"[REDACTED]", "value":"ready"})
        );
    }

    #[test]
    fn canonical_string_objects_match_full_tool_argument_redaction() {
        let canonical = [
            r#"{"input":"plain with \"quotes\", \\ and \n ☺"}"#,
            r#"{"input":"hello"}"#,
            r#"{"Secret":"opaque value"}"#,
            r#"{"origin":"/home/customer/file"}"#,
            r#"{"input":"https://user:password@example.local/"}"#,
            r#"{"input":"sk-fixtureDefinitelySecret12345"}"#,
        ];
        let fallback = [
            r#"{"input":"\u0061"}"#,
            r#"{"input":"\ud83d\ude42"}"#,
            r#"{"input":"\/home\/customer\/file"}"#,
            r#"{"\u0061pi_key":"opaque value"}"#,
            r#"{"input": "space"}"#,
            r#"{"input":"first","input":"second"}"#,
            r#"{"input":"first","token":"secret"}"#,
            r#"{"input":"invalid\q"}"#,
            r#"{"input":"value""}"#,
            " \t{\"input\":\"space\"}\r\n",
            "\u{a0}{\"input\":\"invalid outer whitespace\"}",
        ];
        for (cases, fast_path) in [(canonical.as_slice(), true), (fallback.as_slice(), false)] {
            for &source in cases {
                assert_eq!(
                    redact_canonical_string_object(source).is_some(),
                    fast_path,
                    "{source}"
                );
                let expected = serde_json::from_str::<serde_json::Value>(source)
                    .map(|value| serde_json::to_string(&redact_public_value(&value)).unwrap())
                    .unwrap_or_else(|_| r#""[REDACTED]""#.to_string());
                assert_eq!(redact_tool_arguments(source), expected, "{source}");
            }
        }
    }

    #[tokio::test]
    async fn callback_runs_without_holding_the_subscriber_mutex() {
        let fanout = Arc::new(PublicEventFanout::default());
        let weak_fanout = Arc::downgrade(&fanout);
        let lock_was_available = Arc::new(AtomicBool::new(false));
        fanout.subscribe(
            Box::new({
                let lock_was_available = lock_was_available.clone();
                move |_| {
                    let fanout = weak_fanout.upgrade().expect("fan-out remains alive");
                    lock_was_available
                        .store(fanout.subscribers.try_lock().is_ok(), Ordering::SeqCst);
                }
            }),
            true,
        );

        fanout
            .emit_with(&CancellationToken::new(), false, || AgentEvent::AgentStart)
            .await;

        assert!(
            lock_was_available.load(Ordering::SeqCst),
            "callbacks must run after the subscriber snapshot releases its lock"
        );
    }

    #[tokio::test]
    async fn filtered_listeners_do_not_request_a_tool_delta_snapshot() {
        let fanout = Arc::new(PublicEventFanout::default());
        fanout.subscribe(
            Box::new(|_| panic!("tool delta reached filtered listener")),
            false,
        );
        fanout
            .emit_with(&CancellationToken::new(), true, || {
                panic!("tool delta snapshot was constructed without a listener")
            })
            .await;
    }

    #[tokio::test]
    async fn tool_delta_fanout_matches_public_redaction_of_both_views() {
        use opi_ai::message::Message;
        use opi_ai::stream::AssistantStreamEvent;
        use opi_ai::test_support::faux::{faux_assistant_message, faux_tool_call};

        let message = faux_assistant_message([faux_tool_call(
            "write",
            serde_json::from_str(r#"{"api_key":"synthetic-secret","value":"visible"}"#).unwrap(),
            Some("fixture".into()),
        )]);
        let event = AssistantStreamEvent::ToolCallDelta {
            content_index: 0,
            delta: "synthetic-secret".into(),
            partial: message.clone().into(),
        };
        let expected = serde_json::to_value(
            AgentEvent::MessageUpdate {
                message: AgentMessage::Llm(Message::Assistant(message)),
                assistant_event: Box::new(event.clone()),
            }
            .redacted_for_public(),
        )
        .unwrap();
        let fanout = Arc::new(PublicEventFanout::default());
        let seen = Arc::new(AtomicBool::new(false));
        fanout.subscribe(
            Box::new({
                let seen = seen.clone();
                move |event| {
                    let actual = serde_json::to_value(event).unwrap();
                    assert_eq!(actual, expected);
                    assert!(!actual.to_string().contains("synthetic-secret"));
                    seen.store(true, Ordering::SeqCst);
                }
            }),
            true,
        );
        LoopEventSink::subscribers(fanout, CancellationToken::new())
            .emit_tool_delta(&event)
            .await;
        assert!(seen.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn active_preview_matches_full_delivery_as_subscriptions_change() {
        use opi_ai::test_support::faux::{faux_assistant_message, faux_tool_call};
        let fanout = Arc::new(PublicEventFanout::default());
        let sink = LoopEventSink::subscribers(fanout.clone(), CancellationToken::new());
        let log = Arc::new(Mutex::new(Vec::new()));
        let first_log = log.clone();
        let first = fanout.subscribe_previews(Box::new(move |view: AgentEventView<'_>| {
            if let AgentEventView::ToolCallDelta {
                content_index,
                arguments,
            } = view
            {
                first_log
                    .lock()
                    .unwrap()
                    .push((1, content_index, arguments.map(str::to_owned)));
            }
        }));
        let delta = |idx| AssistantStreamEvent::ToolCallDelta {
            content_index: idx,
            delta: "private".into(),
            partial: faux_assistant_message([faux_tool_call(
                "test",
                serde_json::Map::from_iter([
                    (String::from("api_key"), serde_json::json!("private")),
                    (String::from("x"), serde_json::json!("🙂")),
                ]),
                Some("id".into()),
            )])
            .into(),
        };
        sink.emit_tool_delta(&delta(0)).await;
        let middle_log = log.clone();
        let middle = fanout.subscribe(
            Box::new(move |event| {
                if let AgentEvent::MessageUpdate {
                    assistant_event, ..
                } = event
                    && let AssistantStreamEvent::ToolCallDelta {
                        content_index,
                        partial,
                        ..
                    } = assistant_event.as_ref()
                {
                    let arguments = match partial.content.get(*content_index) {
                        Some(AssistantContent::ToolCall { tool_call }) => {
                            Some(tool_call.arguments.clone())
                        }
                        _ => None,
                    };
                    middle_log
                        .lock()
                        .unwrap()
                        .push((2, *content_index, arguments));
                }
            }),
            true,
        );
        let third_log = log.clone();
        fanout.subscribe_previews(Box::new(move |view: AgentEventView<'_>| {
            if let AgentEventView::ToolCallDelta {
                content_index,
                arguments,
            } = view
            {
                third_log
                    .lock()
                    .unwrap()
                    .push((3, content_index, arguments.map(str::to_owned)));
            }
        }));
        sink.emit_tool_delta(&delta(0)).await;
        middle.unsubscribe();
        first.unsubscribe();
        sink.emit_tool_delta(&delta(1)).await;
        let log = log.lock().unwrap();
        assert_eq!(
            log.iter()
                .map(|(id, slot, _)| (*id, *slot))
                .collect::<Vec<_>>(),
            [(1, 0), (1, 0), (2, 0), (3, 0), (3, 1)]
        );
        for (_, slot, args) in log.iter() {
            if *slot == 1 {
                assert!(args.is_none());
            } else {
                assert_eq!(
                    serde_json::from_str::<serde_json::Value>(args.as_ref().unwrap()).unwrap(),
                    serde_json::json!({"api_key":"[REDACTED]","x":"🙂"})
                );
            }
        }
    }

    #[test]
    fn growing_string_redaction_matches_whole_values_at_every_character() {
        let samples = [
            "plain 🙂 C:/temp",
            "one\ntwo /home/user",
            "other \\\\server",
            "nospaceletters",
            "one https://worker:password@server",
            "word\nurl?access_token=value",
            "one sk-123456789012345678901",
            "other eyJ12345678901.A.B",
            "safe\nXghp_123456789012345678901234567890123456 END",
            "safe AIza12345678901234567890123456789012345",
            "embedded XC:/okay",
        ];
        for key in ["input", "api_key"] {
            for text in samples {
                let mut accepted = 0;
                for end in text.char_indices().map(|(i, c)| i + c.len_utf8()) {
                    let full = should_redact_public_field(key, &text[..end]);
                    let incremental =
                        crate::diagnostic::redact_growing_string(key, &text[..end], accepted);
                    assert_eq!(incremental.is_some(), full, "{key} {:?}", &text[..end]);
                    accepted = if full { 0 } else { end };
                }
            }
        }
    }

    #[tokio::test]
    async fn reuse_tool_delta_buffers_after_subscribers_release_them() {
        use opi_ai::test_support::faux::{faux_assistant_message, faux_tool_call};

        fn views(event: &AgentEvent) -> (&String, &String) {
            let AgentEvent::MessageUpdate {
                message: AgentMessage::Llm(Message::Assistant(message)),
                assistant_event,
            } = event
            else {
                panic!("expected an assistant update");
            };
            let AssistantStreamEvent::ToolCallDelta { partial, delta, .. } =
                assistant_event.as_ref()
            else {
                panic!("expected a tool delta");
            };
            assert_eq!(delta, "[REDACTED]");
            assert_eq!(message, partial.as_ref());
            fn arguments(message: &AssistantMessage) -> &String {
                let AssistantContent::ToolCall { tool_call } = &message.content[0] else {
                    panic!("expected a tool call");
                };
                &tool_call.arguments
            }
            (arguments(message), arguments(partial))
        }

        let retained = Arc::new(Mutex::new(None));
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let fanout = Arc::new(PublicEventFanout::default());
        fanout.subscribe_async({
            let retained = retained.clone();
            let count = count.clone();
            move |event, _| {
                if count.fetch_add(1, Ordering::SeqCst) == 0 {
                    *retained.lock().unwrap() = Some(event);
                }
                async {}
            }
        });
        fanout.subscribe(
            Box::new(|event| {
                let (arguments, _) = views(event);
                let value: serde_json::Value = serde_json::from_str(arguments).unwrap();
                assert_eq!(value["nested"]["api_key"], "[REDACTED]");
            }),
            true,
        );
        let sink = LoopEventSink::subscribers(fanout, CancellationToken::new());
        let delta = |value: String| AssistantStreamEvent::ToolCallDelta {
            content_index: 0,
            delta: "raw input".into(),
            partial: faux_assistant_message([faux_tool_call(
                "write",
                serde_json::from_value(serde_json::json!({
                    "nested": {"api_key": "synthetic-secret"}, "value": value
                }))
                .unwrap(),
                Some("fixture".into()),
            )])
            .into(),
        };

        sink.emit_tool_delta(&delta("first".into())).await;
        assert!(sink.tool_updates.lock().unwrap().spare.is_none());
        let event = retained.lock().unwrap().take().unwrap();
        let weak = Arc::downgrade(&event);
        let original = views(&event).0.clone();

        sink.emit_tool_delta(&delta("x".repeat(16_384))).await;
        sink.emit_tool_delta(&delta("last".into())).await;
        let updates = sink.tool_updates.lock().unwrap();
        let (left, right) = views(updates.spare.as_ref().unwrap());
        assert!(right.capacity() >= 16_384);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(left).unwrap()["value"],
            "last"
        );
        assert_eq!(views(&event).0, &original);
        drop(event);
        assert!(weak.upgrade().is_none());
        assert_eq!(count.load(Ordering::SeqCst), 3);
    }
}

/// Events emitted during the agent loop lifecycle.
#[non_exhaustive]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum AgentEvent {
    /// The agent loop has started.
    AgentStart,
    /// The agent loop has ended. No more loop events will be emitted.
    AgentEnd {
        /// In-run conversation snapshot, including previously seeded history.
        messages: Vec<AgentMessage>,
        /// Messages completed during this run, in MessageEnd order.
        /// An aborted assistant can appear here before durable state rolls back.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        new_messages: Vec<AgentMessage>,
    },
    /// A new turn (provider request/response cycle) has started.
    TurnStart,
    /// A turn has ended with the assistant message and any tool results.
    TurnEnd {
        message: AgentMessage,
        tool_results: Vec<opi_ai::message::ToolResultMessage>,
    },
    /// An input, assistant, or tool-result message is available to observers.
    MessageStart { message: AgentMessage },
    /// An assistant message has been updated with a stream event.
    MessageUpdate {
        message: AgentMessage,
        #[serde(
            serialize_with = "serde_json_bridge::serialize",
            deserialize_with = "deserialize_boxed_stream_event"
        )]
        assistant_event: Box<opi_ai::stream::AssistantStreamEvent>,
    },
    /// An input, assistant, or tool-result message is complete for this run.
    MessageEnd { message: AgentMessage },
    /// Tool execution is about to begin.
    ToolExecutionStart {
        tool_call_id: String,
        tool_name: String,
        args: serde_json::Value,
    },
    /// Tool execution has produced a progress update.
    ToolExecutionUpdate {
        tool_call_id: String,
        tool_name: String,
        /// Proposal delivered by the adapter before Agent argument normalization.
        args: serde_json::Value,
        partial_result: serde_json::Value,
    },
    /// Tool execution has completed.
    ToolExecutionEnd {
        tool_call_id: String,
        tool_name: String,
        result: serde_json::Value,
        details: Option<serde_json::Value>,
        is_error: bool,
        #[serde(default)]
        truncated: bool,
        /// Tool-owned structured failure context lifted from
        /// `ToolResult::diagnostics`. Public event emission redacts this context together
        /// with `details`; it is NOT carried on the provider-facing
        /// `ToolResultMessage`. Empty for success/no-diagnostics results and
        /// omitted from the wire when empty (`skip_serializing_if`).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        diagnostics: Vec<ToolDiagnostic>,
    },
    /// Queue messages were delivered to the conversation.
    QueueUpdate {
        steering: Vec<String>,
        follow_up: Vec<String>,
    },
    /// A retryable provider error occurred; a retry attempt is starting.
    AutoRetryStart {
        attempt: u32,
        max_attempts: u32,
        delay_ms: u64,
        error_message: String,
    },
    /// A retry attempt concluded (either successfully or after exhausting attempts).
    AutoRetryEnd {
        success: bool,
        attempt: u32,
        final_error: Option<String>,
    },
    /// Compaction has started. Emitted by the harness outside the agent loop.
    CompactionStart { reason: CompactionReason },
    /// Compaction has finished. Emitted by the harness outside the agent loop.
    CompactionEnd {
        reason: CompactionReason,
        result: Option<CompactionResult>,
        aborted: bool,
        error_message: Option<String>,
    },
    /// Session persistence failed (disk full, permissions, etc.).
    SessionPersistError { message: String },
}

impl AgentEvent {
    fn is_tool_delta(&self) -> bool {
        matches!(
            self,
            Self::MessageUpdate { assistant_event, .. }
                if matches!(assistant_event.as_ref(), opi_ai::stream::AssistantStreamEvent::ToolCallDelta { .. })
        )
    }

    pub fn redacted_for_public(&self) -> Self {
        match self {
            AgentEvent::AgentEnd {
                messages,
                new_messages,
            } => AgentEvent::AgentEnd {
                messages: messages.iter().map(redact_agent_message).collect(),
                new_messages: new_messages.iter().map(redact_agent_message).collect(),
            },
            AgentEvent::TurnEnd {
                message,
                tool_results,
            } => AgentEvent::TurnEnd {
                message: redact_agent_message(message),
                tool_results: tool_results
                    .iter()
                    .map(redact_tool_result_message)
                    .collect(),
            },
            AgentEvent::MessageStart { message } => AgentEvent::MessageStart {
                message: redact_agent_message(message),
            },
            AgentEvent::MessageUpdate {
                message,
                assistant_event,
            } => AgentEvent::MessageUpdate {
                message: redact_agent_message(message),
                assistant_event: Box::new(redact_assistant_stream_event(assistant_event)),
            },
            AgentEvent::MessageEnd { message } => AgentEvent::MessageEnd {
                message: redact_agent_message(message),
            },
            AgentEvent::ToolExecutionStart {
                tool_call_id,
                tool_name,
                args,
            } => AgentEvent::ToolExecutionStart {
                tool_call_id: tool_call_id.clone(),
                tool_name: tool_name.clone(),
                args: redact_public_value(args),
            },
            AgentEvent::ToolExecutionUpdate {
                tool_call_id,
                tool_name,
                args,
                partial_result,
            } => AgentEvent::ToolExecutionUpdate {
                tool_call_id: tool_call_id.clone(),
                tool_name: tool_name.clone(),
                args: redact_public_value(args),
                partial_result: redact_public_value(partial_result),
            },
            AgentEvent::ToolExecutionEnd {
                tool_call_id,
                tool_name,
                result,
                details,
                is_error,
                truncated,
                diagnostics,
            } => AgentEvent::ToolExecutionEnd {
                tool_call_id: tool_call_id.clone(),
                tool_name: tool_name.clone(),
                result: CONVERSATION_SECRET_REDACTOR.redact(result),
                details: details.as_ref().map(redact_public_value),
                is_error: *is_error,
                truncated: *truncated,
                diagnostics: diagnostics
                    .iter()
                    .map(|d| crate::tool::ToolDiagnostic {
                        code: d.code.clone(),
                        message: redact_text(&d.message, RedactionMode::Summary),
                        context: redact_public_value(&d.context),
                    })
                    .collect(),
            },
            AgentEvent::AutoRetryStart {
                attempt,
                max_attempts,
                delay_ms,
                error_message,
            } => AgentEvent::AutoRetryStart {
                attempt: *attempt,
                max_attempts: *max_attempts,
                delay_ms: *delay_ms,
                error_message: redact_text(error_message, RedactionMode::Summary),
            },
            AgentEvent::AutoRetryEnd {
                success,
                attempt,
                final_error,
            } => AgentEvent::AutoRetryEnd {
                success: *success,
                attempt: *attempt,
                final_error: final_error
                    .as_ref()
                    .map(|error| redact_text(error, RedactionMode::Summary)),
            },
            AgentEvent::CompactionEnd {
                reason,
                result,
                aborted,
                error_message,
            } => AgentEvent::CompactionEnd {
                reason: *reason,
                result: result.as_ref().map(redact_compaction_result),
                aborted: *aborted,
                error_message: error_message
                    .as_ref()
                    .map(|message| classify_compaction_error(message).into_public()),
            },
            AgentEvent::SessionPersistError { .. } => AgentEvent::SessionPersistError {
                message: ClassifiedPublicText::Untrusted.into_public(),
            },
            other => other.clone(),
        }
    }
}

/// Dynamic model/tool-derived text is not safe merely because it is called a
/// summary. Only exact core-owned closed messages may cross unchanged.
enum ClassifiedPublicText {
    SafeClosed(&'static str),
    Untrusted,
}

impl ClassifiedPublicText {
    fn into_public(self) -> String {
        match self {
            ClassifiedPublicText::SafeClosed(message) => message.to_owned(),
            ClassifiedPublicText::Untrusted => "[REDACTED]".to_owned(),
        }
    }
}

fn classify_compaction_error(message: &str) -> ClassifiedPublicText {
    match message {
        "compaction produced no output" => {
            ClassifiedPublicText::SafeClosed("compaction produced no output")
        }
        _ => ClassifiedPublicText::Untrusted,
    }
}

fn redact_compaction_result(result: &CompactionResult) -> CompactionResult {
    CompactionResult {
        // Core summaries contain prompt/tool text and hook summaries are
        // extension-controlled. Both are untrusted at the public boundary.
        summary: ClassifiedPublicText::Untrusted.into_public(),
        first_kept_entry_id: redact_text(&result.first_kept_entry_id, RedactionMode::Summary),
        tokens_before: result.tokens_before,
        tokens_after: result.tokens_after,
    }
}

/// Conversation-echo scrubber for the public event boundary.
///
/// User prompts, tool results, and tool execution results are echoed back to
/// the same client that produced them, so they are intended product output and
/// are deliberately NOT reduced to summary redaction (which would redact
/// paths and ordinary tool output and break transcript and TUI consumers).
/// Only recognized credential patterns are scrubbed, so a live secret read by
/// a tool cannot cross into JSON/NDJSON/RPC output byte-for-byte.
static CONVERSATION_SECRET_REDACTOR: LazyLock<SecretRedactor> =
    LazyLock::new(SecretRedactor::default);

/// Scrub recognized credential patterns from one conversation text leaf.
///
/// A matching leaf is replaced wholesale with `[REDACTED]`, matching the
/// streaming proxy's established secret-scrubbing semantics.
fn scrub_conversation_text(text: &str) -> String {
    match CONVERSATION_SECRET_REDACTOR.redact(&serde_json::Value::String(text.to_owned())) {
        serde_json::Value::String(scrubbed) => scrubbed,
        _ => text.to_owned(),
    }
}

fn scrub_input_content(content: &opi_ai::message::InputContent) -> opi_ai::message::InputContent {
    match content {
        opi_ai::message::InputContent::Text { text } => opi_ai::message::InputContent::Text {
            text: scrub_conversation_text(text),
        },
        other => other.clone(),
    }
}

fn scrub_output_content(
    content: &opi_ai::message::OutputContent,
) -> opi_ai::message::OutputContent {
    match content {
        opi_ai::message::OutputContent::Text { text } => opi_ai::message::OutputContent::Text {
            text: scrub_conversation_text(text),
        },
        other => other.clone(),
    }
}

fn redact_agent_message(message: &AgentMessage) -> AgentMessage {
    match message {
        AgentMessage::Llm(opi_ai::message::Message::User(user)) => AgentMessage::Llm(
            opi_ai::message::Message::User(opi_ai::message::UserMessage {
                content: user.content.iter().map(scrub_input_content).collect(),
                timestamp_ms: user.timestamp_ms,
            }),
        ),
        AgentMessage::Llm(opi_ai::message::Message::Assistant(assistant)) => AgentMessage::Llm(
            opi_ai::message::Message::Assistant(redact_assistant_message(assistant)),
        ),
        AgentMessage::Llm(opi_ai::message::Message::ToolResult(tool_result)) => AgentMessage::Llm(
            opi_ai::message::Message::ToolResult(redact_tool_result_message(tool_result)),
        ),
        other => other.clone(),
    }
}

fn redact_assistant_message(
    message: &opi_ai::message::AssistantMessage,
) -> opi_ai::message::AssistantMessage {
    redact_assistant_with_content(
        message,
        message
            .content
            .iter()
            .map(redact_assistant_content)
            .collect(),
    )
}

fn redact_tool_update(message: &mut AssistantMessage) {
    for content in &mut message.content {
        match content {
            AssistantContent::Text { signature, .. } => *signature = None,
            AssistantContent::ToolCall { tool_call } => redact_tool_metadata(tool_call),
            _ => {}
        }
    }
    let content = std::mem::take(&mut message.content);
    *message = redact_assistant_with_content(message, content);
}

fn redact_assistant_with_content(
    message: &opi_ai::message::AssistantMessage,
    content: Vec<opi_ai::message::AssistantContent>,
) -> opi_ai::message::AssistantMessage {
    opi_ai::message::AssistantMessage {
        projection: message.projection.clone(),
        content,
        api: message.api.clone(),
        provider: message.provider.clone(),
        model: message.model.clone(),
        response_model: message.response_model.clone(),
        wire: message.wire,
        response_id: message.response_id.clone(),
        usage: message.usage.clone(),
        stop_reason: message.stop_reason,
        error_message: message
            .error_message
            .as_ref()
            .map(|error| redact_text(error, RedactionMode::Summary)),
        timestamp_ms: message.timestamp_ms,
        diagnostics: Vec::new(),
        duration_ms: None,
        raw_stop_reason: None,
        provider_thinking_level: None,
        // The deferred handle carries source-owned identity with no
        // credential; pass it through so redacted events keep the pending
        // terminal intact (task 20.50).
        deferred: message.deferred.clone(),
    }
}

fn redact_assistant_content(
    content: &opi_ai::message::AssistantContent,
) -> opi_ai::message::AssistantContent {
    match content {
        opi_ai::message::AssistantContent::Text { text, .. } => {
            opi_ai::message::AssistantContent::Text {
                text: text.clone(),
                signature: None,
            }
        }
        // Provider continuation metadata is part of the assistant conversation
        // content and must remain byte-for-byte intact alongside its thinking.
        opi_ai::message::AssistantContent::Thinking { .. }
        | opi_ai::message::AssistantContent::RedactedThinking { .. } => content.clone(),
        opi_ai::message::AssistantContent::ToolCall { tool_call } => {
            opi_ai::message::AssistantContent::ToolCall {
                tool_call: redact_tool_call(tool_call),
            }
        }
        other => other.clone(),
    }
}

fn redact_tool_call(tool_call: &opi_ai::message::ToolCall) -> opi_ai::message::ToolCall {
    let mut public = opi_ai::message::ToolCall {
        id: tool_call.id.clone(),
        name: tool_call.name.clone(),
        arguments: redact_tool_arguments(&tool_call.arguments),
        namespace: tool_call.namespace.clone(),
        arguments_error: tool_call.arguments_error.clone(),
        signature: None,
    };
    redact_tool_metadata(&mut public);
    public
}

fn redact_tool_metadata(tool_call: &mut opi_ai::message::ToolCall) {
    if let Some(error) = &mut tool_call.arguments_error {
        *error = redact_text(error, RedactionMode::Summary);
    }
    tool_call.signature = None;
}

fn redact_tool_arguments(arguments: &str) -> String {
    const REDACTED_ARGUMENTS: &str = r#""[REDACTED]""#;
    // A streamed object often ends inside a value. A closing brace is
    // necessary for a complete object, which still goes through JSON parsing.
    let trimmed = arguments.trim();
    if trimmed.starts_with('{') && !trimmed.ends_with('}') {
        return REDACTED_ARGUMENTS.to_owned();
    }
    if let Some(arguments) = redact_canonical_string_object(arguments) {
        return arguments;
    }
    serde_json::from_str::<serde_json::Value>(arguments)
        .and_then(|mut value| {
            redact_public_value_in_place(&mut value);
            serde_json::to_string(&value)
        })
        .unwrap_or_else(|_| REDACTED_ARGUMENTS.to_owned())
}

/// Grammar tool previews wrap text in a compact object with one property.
/// Reuse the encoding after validating this shape and checking the decoded
/// value. Other JSON forms use the normal parser and serializer.
fn redact_canonical_string_object(arguments: &str) -> Option<String> {
    let (key, encoded_value) = arguments
        .strip_prefix("{\"")?
        .strip_suffix('}')?
        .split_once("\":")?;
    encoded_value.strip_prefix('"')?.strip_suffix('"')?;
    if key
        .bytes()
        .any(|byte| matches!(byte, b'"' | b'\\' | 0..=31))
    {
        return None;
    }

    let decoded;
    let value = if encoded_value.contains('\\') {
        // serde_json uses the short escapes when possible. Unicode escapes
        // and escaped slashes can have a different canonical spelling.
        if encoded_value.contains(r"\u") || encoded_value.contains(r"\/") {
            return None;
        }
        decoded = serde_json::from_str::<String>(encoded_value).ok()?;
        decoded.as_str()
    } else {
        serde_json::from_str::<&str>(encoded_value).ok()?
    };
    Some(if should_redact_public_field(key, value) {
        format!(r#"{{"{key}":"[REDACTED]"}}"#)
    } else {
        arguments.to_owned()
    })
}

fn redact_tool_result_message(
    message: &opi_ai::message::ToolResultMessage,
) -> opi_ai::message::ToolResultMessage {
    opi_ai::message::ToolResultMessage {
        not_executed: message.not_executed,
        tool_call_id: message.tool_call_id.clone(),
        tool_name: message.tool_name.clone(),
        content: message.content.iter().map(scrub_output_content).collect(),
        details: message.details.as_ref().map(redact_public_value),
        is_error: message.is_error,
        truncated: message.truncated,
        timestamp_ms: message.timestamp_ms,
    }
}

fn redact_assistant_stream_event(
    event: &opi_ai::stream::AssistantStreamEvent,
) -> opi_ai::stream::AssistantStreamEvent {
    use opi_ai::stream::AssistantStreamEvent;

    match event {
        AssistantStreamEvent::Start { partial } => AssistantStreamEvent::Start {
            partial: redact_assistant_message(partial),
        },
        AssistantStreamEvent::TextStart {
            content_index,
            partial,
        } => AssistantStreamEvent::TextStart {
            content_index: *content_index,
            partial: redact_assistant_message(partial),
        },
        AssistantStreamEvent::TextDelta {
            content_index,
            delta,
            partial,
        } => AssistantStreamEvent::TextDelta {
            content_index: *content_index,
            delta: delta.clone(),
            partial: redact_assistant_message(partial),
        },
        AssistantStreamEvent::TextEnd {
            content_index,
            content,
            partial,
        } => AssistantStreamEvent::TextEnd {
            content_index: *content_index,
            content: content.clone(),
            partial: redact_assistant_message(partial),
        },
        AssistantStreamEvent::ThinkingStart {
            content_index,
            partial,
        } => AssistantStreamEvent::ThinkingStart {
            content_index: *content_index,
            partial: redact_assistant_message(partial),
        },
        AssistantStreamEvent::ThinkingDelta {
            content_index,
            delta,
            partial,
        } => AssistantStreamEvent::ThinkingDelta {
            content_index: *content_index,
            delta: delta.clone(),
            partial: redact_assistant_message(partial),
        },
        AssistantStreamEvent::ThinkingEnd {
            content_index,
            content,
            partial,
        } => AssistantStreamEvent::ThinkingEnd {
            content_index: *content_index,
            content: content.clone(),
            partial: redact_assistant_message(partial),
        },
        AssistantStreamEvent::ToolCallStart {
            content_index,
            partial,
        } => AssistantStreamEvent::ToolCallStart {
            content_index: *content_index,
            partial: redact_assistant_message(partial),
        },
        AssistantStreamEvent::ToolCallDelta {
            content_index,
            partial,
            ..
        } => AssistantStreamEvent::ToolCallDelta {
            content_index: *content_index,
            delta: "[REDACTED]".to_owned(),
            partial: redact_assistant_message(partial).into(),
        },
        AssistantStreamEvent::ToolCallEnd {
            content_index,
            tool_call,
            partial,
        } => AssistantStreamEvent::ToolCallEnd {
            content_index: *content_index,
            tool_call: redact_tool_call(tool_call),
            partial: redact_assistant_message(partial),
        },
        AssistantStreamEvent::Done { reason, message } => AssistantStreamEvent::Done {
            reason: *reason,
            message: redact_assistant_message(message),
        },
        // Legacy in-band error terminal: only historical saved events can
        // reach this arm (current producers emit typed failures); redaction
        // preserves the read-only historical shape.
        AssistantStreamEvent::Error { reason, message } => AssistantStreamEvent::Error {
            reason: *reason,
            message: redact_assistant_message(message),
        },
        other => other.clone(),
    }
}

fn deserialize_boxed_stream_event<'de, D>(
    deserializer: D,
) -> Result<Box<opi_ai::stream::AssistantStreamEvent>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v = serde_json::Value::deserialize(deserializer)?;
    let event: opi_ai::stream::AssistantStreamEvent =
        serde_json::from_value(v).map_err(serde::de::Error::custom)?;
    Ok(Box::new(event))
}

mod serde_json_bridge {
    use serde::{Serialize as _, Serializer};

    pub fn serialize<T, S>(value: &T, serializer: S) -> Result<S::Ok, S::Error>
    where
        T: serde::Serialize,
        S: Serializer,
    {
        serde_json::to_value(value)
            .map_err(serde::ser::Error::custom)
            .and_then(|v| v.serialize(serializer))
    }
}
