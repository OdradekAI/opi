use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use crate::codex_resources::{CleanupError, CleanupHandle, CleanupReport, SessionResourceOwner};
use crate::provider::{CacheRetention, Request};
use crate::retained_sessions::{Clock, RetainedSessions};

const PROMPT_CAPACITY: usize = 1_024;
const PROMPT_BYTES: usize = 8 * 1024 * 1024;
const PROMPT_TTL: Duration = Duration::from_secs(5 * 60);

pub(super) struct PromptCache {
    entries: Arc<RetainedSessions<Arc<str>>>,
    // Only actively computing usage may hold a write marker. Removing it at
    // cleanup invalidates old factories without cancelling their replies.
    active: Mutex<HashMap<Arc<str>, PendingWrites>>,
}

#[derive(Default)]
struct PendingWrites {
    marker: Arc<()>,
    count: usize,
}

impl Default for PromptCache {
    fn default() -> Self {
        Self {
            entries: Arc::new(RetainedSessions::new(
                PROMPT_CAPACITY,
                PROMPT_BYTES,
                PROMPT_TTL,
                Clock::Host,
            )),
            active: Mutex::default(),
        }
    }
}

impl PromptCache {
    pub(super) fn begin(self: &Arc<Self>, request: &Request) -> Option<CacheWrite> {
        Some(self.begin_session(Self::session(request)?.into()))
    }

    pub(super) fn session(request: &Request) -> Option<&str> {
        request
            .session_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .filter(|_| request.cache_retention != CacheRetention::Disabled)
    }

    pub(super) fn begin_session(self: &Arc<Self>, session: Arc<str>) -> CacheWrite {
        let marker = {
            let mut active = self.active.lock().unwrap();
            let pending = active.entry(session.clone()).or_default();
            pending.count += 1;
            pending.marker.clone()
        };
        CacheWrite {
            cache: self.clone(),
            session,
            marker,
        }
    }
}

pub(super) struct CacheWrite {
    cache: Arc<PromptCache>,
    session: Arc<str>,
    marker: Arc<()>,
}

impl CacheWrite {
    pub(super) fn replace(&self, prompt: Arc<str>) -> Option<Arc<str>> {
        let active = self.cache.active.lock().unwrap();
        let current = active.get(&self.session)?;
        if Arc::ptr_eq(&current.marker, &self.marker) {
            let bytes = prompt.len();
            self.cache
                .entries
                .insert(self.session.clone(), prompt, bytes)
        } else {
            None
        }
    }
}

impl Drop for CacheWrite {
    fn drop(&mut self) {
        let mut active = self.cache.active.lock().unwrap();
        let Some(current) = active
            .get_mut(&self.session)
            .filter(|current| Arc::ptr_eq(&current.marker, &self.marker))
        else {
            return;
        };
        current.count -= 1;
        if current.count == 0 {
            active.remove(&self.session);
        }
    }
}

/// The weak view participates in cleanup without pinning the provider cache.
pub(super) struct PromptCacheOwner {
    cache: Weak<PromptCache>,
    namespace: Weak<Self>,
}

impl PromptCacheOwner {
    pub(super) fn new(cache: &Arc<PromptCache>) -> Arc<Self> {
        Arc::new_cyclic(|namespace| Self {
            cache: Arc::downgrade(cache),
            namespace: namespace.clone(),
        })
    }
}

impl SessionResourceOwner for PromptCacheOwner {
    fn new_namespace(&self) -> Arc<dyn SessionResourceOwner> {
        // Clones and registrations of the same explicit Faux provider share
        // its script, deferred state and prompt usage cache.
        self.namespace
            .upgrade()
            .expect("Faux namespace is Arc-owned")
    }

    fn has_cleanup_work(&self) -> bool {
        self.cache.strong_count() != 0
    }

    fn cleanup_session_resources(&self, session: Option<&str>) -> CleanupHandle {
        if session == Some("") {
            return CleanupHandle::failed(CleanupError::EmptySessionId);
        }
        let task = self.cache.upgrade().and_then(|cache| {
            let mut active = cache.active.lock().unwrap();
            if let Some(session) = session {
                active.remove(session);
            } else {
                *active = HashMap::new();
            }
            cache.entries.cleanup(session).1
        });
        CleanupHandle::from_future(async move {
            if let Some(task) = task {
                task.wait().await;
            }
            Ok(CleanupReport::default())
        })
    }
}
