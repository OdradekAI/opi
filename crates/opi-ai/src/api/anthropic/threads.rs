//! Anthropic's server-side conversation continuation.
//!
//! The full compiled body remains the source of truth. The session cache holds
//! a fingerprint and reply ID; an admitted attempt keeps its chosen projection
//! and at most one semantic resend across transport retries.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::provider::{CacheRetention, Request};
use crate::stream::AssistantDiagnostic;

pub(super) const BETA: &str = "message-threads-2026-08-12";
const MAX_SESSIONS: usize = 10_000;

pub(super) fn eligible(request: &Request, compat: Option<bool>, endpoint: &str) -> bool {
    request.cache_retention != CacheRetention::Disabled
        && request
            .session_id
            .as_deref()
            .is_some_and(|id| !id.is_empty())
        && compat.unwrap_or_else(|| {
            url::Url::parse(endpoint).is_ok_and(|url| url.host_str() == Some("api.anthropic.com"))
        })
}

#[derive(Clone)]
struct Reply {
    count: usize,
    hash: [u8; 32],
    id: Arc<str>,
}

enum Entry {
    Reply(Reply),
    Disabled,
}

#[derive(Default)]
struct Sessions {
    entries: HashMap<Arc<str>, (u64, Entry)>,
    oldest: BTreeMap<u64, Arc<str>>,
    serial: u64,
}

impl Sessions {
    fn remove(&mut self, id: &str) {
        if let Some((serial, _)) = self.entries.remove(id) {
            self.oldest.remove(&serial);
        }
    }

    fn insert(&mut self, id: &str, entry: Entry) {
        self.remove(id);
        self.serial += 1;
        let id = Arc::<str>::from(id);
        self.entries.insert(id.clone(), (self.serial, entry));
        self.oldest.insert(self.serial, id);
        if self.entries.len() > MAX_SESSIONS
            && let Some((_, oldest)) = self.oldest.pop_first()
        {
            self.entries.remove(&oldest);
        }
    }
}

static SESSIONS: LazyLock<Mutex<Sessions>> = LazyLock::new(Mutex::default);

pub(crate) fn cleanup(session: Option<&str>) {
    let mut sessions = SESSIONS.lock().unwrap();
    if let Some(session) = session {
        sessions.remove(session);
    } else {
        sessions.entries.clear();
        sessions.oldest.clear();
    }
}

fn hash_json(hash: &mut Sha256, value: impl serde::Serialize) {
    let bytes = serde_json::to_vec(&value).expect("JSON wire values serialize");
    hash.update((bytes.len() as u64).to_le_bytes());
    hash.update(bytes);
}

fn normalized_message(value: &Value) -> Value {
    match value {
        Value::Array(values) => Value::Array(values.iter().map(normalized_message).collect()),
        Value::Object(values) => Value::Object(
            values
                .iter()
                .filter(|(key, _)| *key != "cache_control")
                .map(|(key, value)| {
                    // Attaching a cache breakpoint can also turn shorthand
                    // text into a block array without changing the prefix.
                    let value = match (key.as_str(), value) {
                        ("content", Value::String(text)) => json!([{"type": "text", "text": text}]),
                        _ => normalized_message(value),
                    };
                    (key.clone(), value)
                })
                .collect(),
        ),
        value => value.clone(),
    }
}

fn prefix_hash<'a>(settings: &Sha256, prefix: impl IntoIterator<Item = &'a Value>) -> [u8; 32] {
    let mut hash = settings.clone();
    for message in prefix {
        hash_json(&mut hash, normalized_message(message));
    }
    hash.finalize().into()
}

enum Mode {
    Full,
    Create,
    Continue { count: usize, reply_id: Arc<str> },
}

struct Plan {
    mode: Mode,
    fallback: Option<&'static str>,
}

impl Plan {
    fn prepare(session: &str, settings: &Sha256, messages: &[Value]) -> Self {
        let previous = {
            let sessions = SESSIONS.lock().unwrap();
            match sessions.entries.get(session) {
                Some((_, Entry::Disabled)) => return Self::new(Mode::Full),
                Some((serial, Entry::Reply(reply))) => Some((*serial, reply.clone())),
                None => None,
            }
        };
        if let Some((serial, previous)) = previous
            && messages.len() > previous.count
            && prefix_hash(settings, &messages[..previous.count]) == previous.hash
        {
            let mut sessions = SESSIONS.lock().unwrap();
            // Only one logical call may claim a reply, even when several
            // compare the same transcript at once.
            match sessions.entries.get(session) {
                Some((current, Entry::Reply(_))) if *current == serial => {
                    sessions.remove(session);
                    return Self::new(Mode::Continue {
                        count: previous.count,
                        reply_id: previous.id,
                    });
                }
                Some((_, Entry::Disabled)) => return Self::new(Mode::Full),
                _ => {}
            }
        }
        Self::new(Mode::Create)
    }

    fn new(mode: Mode) -> Self {
        Self {
            mode,
            fallback: None,
        }
    }

    fn diagnostic(&self) -> Option<AssistantDiagnostic> {
        self.fallback.map(|reason| AssistantDiagnostic {
            kind: "anthropic_thread_fallback".into(),
            reason: reason.into(),
            detail: None,
        })
    }
}

#[derive(Default)]
pub(crate) struct CallPlans {
    ordinary: OnceLock<Mutex<Plan>>,
    downgrade: OnceLock<Mutex<Plan>>,
}

impl CallPlans {
    pub(super) fn ordinary_diagnostic(&self) -> Option<AssistantDiagnostic> {
        self.ordinary.get()?.lock().unwrap().diagnostic()
    }
}

pub(super) struct ThreadAttempt<'a> {
    session: &'a str,
    settings: Sha256,
    messages: &'a [Value],
    plan: &'a Mutex<Plan>,
}

impl<'a> ThreadAttempt<'a> {
    pub(super) fn new(
        plans: &'a CallPlans,
        rebuilt: bool,
        session: &'a str,
        provider: &str,
        endpoint: &str,
        body: &'a Value,
        beta: Option<&http::HeaderValue>,
    ) -> Option<Self> {
        let messages = body.get("messages")?.as_array()?;
        let mut settings = Sha256::new();
        hash_json(
            &mut settings,
            (
                provider,
                endpoint,
                &body["model"],
                &body["system"],
                &body["tools"],
                &body["thinking"],
                &body["output_config"],
                &body["tool_choice"],
                beta.map(http::HeaderValue::as_bytes),
                &body["fallbacks"],
            ),
        );
        let slot = if rebuilt {
            &plans.downgrade
        } else {
            &plans.ordinary
        };
        let plan = slot.get_or_init(|| Mutex::new(Plan::prepare(session, &settings, messages)));
        Some(Self {
            session,
            settings,
            messages,
            plan,
        })
    }

    pub(super) fn body<'b>(&self, full: &'b Value) -> Cow<'b, Value> {
        let plan = self.plan.lock().unwrap();
        match &plan.mode {
            Mode::Full => Cow::Borrowed(full),
            Mode::Create => {
                let mut body = full.clone();
                body["thread"] = json!({"type": "create"});
                Cow::Owned(body)
            }
            Mode::Continue { count, reply_id } => {
                let mut body: serde_json::Map<String, Value> = full
                    .as_object()
                    .unwrap()
                    .iter()
                    .filter(|(key, _)| {
                        !matches!(key.as_str(), "system" | "tools" | "messages" | "thread")
                    })
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect();
                body.insert(
                    "messages".into(),
                    Value::Array(self.messages[*count..].to_vec()),
                );
                body.insert(
                    "thread".into(),
                    json!({
                        "type": "continue", "previous_message_id": reply_id.as_ref(),
                    }),
                );
                Cow::Owned(Value::Object(body))
            }
        }
    }

    pub(super) fn can_resend(&self) -> bool {
        let plan = self.plan.lock().unwrap();
        plan.fallback.is_none() && !matches!(plan.mode, Mode::Full)
    }

    pub(super) fn is_threaded(&self) -> bool {
        !matches!(self.plan.lock().unwrap().mode, Mode::Full)
    }

    /// Source-qualified failure before response handoff. Retain only known
    /// reasons; raw server error text can contain credentials or prompt data.
    pub(super) fn resend(&self, status: u16, error: &Value) -> bool {
        let code = error.pointer("/details/error_code").and_then(Value::as_str);
        let (reason, mode) = match code {
            Some("thread_not_found") => ("thread_not_found", Mode::Create),
            Some("thread_already_continued") => ("thread_already_continued", Mode::Create),
            Some("thread_continue_in_flight") => ("thread_continue_in_flight", Mode::Create),
            Some("thread_fingerprint_mismatch") => ("thread_fingerprint_mismatch", Mode::Create),
            Some("thread_unsupported_request") => ("thread_unsupported_request", Mode::Full),
            None if status == 400
                && error["message"]
                    .as_str()
                    .is_some_and(|message| message.contains("thread")) =>
            {
                ("400", Mode::Full)
            }
            _ => return false,
        };
        let mut plan = self.plan.lock().unwrap();
        plan.mode = mode;
        plan.fallback = Some(reason);
        true
    }

    pub(super) fn diagnostic(&self) -> Option<AssistantDiagnostic> {
        self.plan.lock().unwrap().diagnostic()
    }

    pub(super) fn received_headers(&self) {
        let plan = self.plan.lock().unwrap();
        if plan.fallback.is_some() && matches!(plan.mode, Mode::Full) {
            SESSIONS
                .lock()
                .unwrap()
                .insert(self.session, Entry::Disabled);
        }
    }

    pub(super) fn record_reply(&self, id: &str, reply: &[Value]) {
        let prefix = self.messages.iter().chain(reply);
        let entry = Entry::Reply(Reply {
            count: self.messages.len() + reply.len(),
            hash: prefix_hash(&self.settings, prefix),
            id: Arc::from(id),
        });
        SESSIONS.lock().unwrap().insert(self.session, entry);
    }
}
