//! Strict-tool limit recognition and session memory shared by Claude wires.

use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, LazyLock, Mutex};

const MAX_SESSIONS: usize = 10_000;

// Bedrock and Anthropic can serve the same Claude session through different
// Models instances. Store only the opaque ID, never provider error text.
static SESSIONS: LazyLock<Mutex<Sessions>> = LazyLock::new(Mutex::default);

#[derive(Default)]
struct Sessions {
    over_limit: HashSet<Arc<str>>,
    oldest_first: VecDeque<Arc<str>>,
}

pub(super) fn is_limit_message(message: &str) -> bool {
    [
        "The compiled grammar is too large",
        "Too many strict tools (",
        "Schemas contains too many parameters with union types (",
    ]
    .iter()
    .any(|marker| message.contains(marker))
}

pub(crate) fn has_exceeded(session_id: Option<&str>) -> bool {
    session_id.is_some_and(|id| SESSIONS.lock().unwrap().over_limit.contains(id))
}

pub(super) fn mark_exceeded(session_id: Option<&str>) {
    let Some(id) = session_id else { return };
    let mut sessions = SESSIONS.lock().unwrap();
    if sessions.over_limit.contains(id) {
        return;
    }
    let id = Arc::<str>::from(id);
    sessions.over_limit.insert(id.clone());
    sessions.oldest_first.push_back(id);
    if sessions.over_limit.len() > MAX_SESSIONS
        && let Some(oldest) = sessions.oldest_first.pop_front()
    {
        sessions.over_limit.remove(&oldest);
    }
}

pub(crate) fn cleanup(session_id: Option<&str>) {
    let mut sessions = SESSIONS.lock().unwrap();
    match session_id {
        Some(id) => {
            if sessions.over_limit.remove(id) {
                sessions.oldest_first.retain(|entry| entry.as_ref() != id);
            }
        }
        None => *sessions = Sessions::default(),
    }
}
