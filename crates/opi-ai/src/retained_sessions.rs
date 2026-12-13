//! Bounded, expiring local state with a single timer per nonempty cache.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::time::Instant;

type Expiry = (Instant, u64);

pub(crate) struct RetainedSessions<V> {
    state: Mutex<State<V>>,
    capacity: usize,
    max_bytes: usize,
    ttl: Duration,
    clock: Clock,
}

pub(crate) enum Clock {
    #[cfg(feature = "provider-openai-codex-responses")]
    Tokio,
    Host,
}

struct State<V> {
    values: HashMap<Arc<str>, Entry<V>>,
    expires: BTreeMap<Expiry, Arc<str>>,
    next: u64,
    bytes: usize,
    reaper: Option<Reaper>,
}

struct Entry<V> {
    value: V,
    id: Expiry,
    bytes: usize,
}

struct Reaper {
    marker: Arc<()>,
    task: RetentionTimer,
}

pub(crate) enum RetentionTimer {
    #[cfg(feature = "provider-openai-codex-responses")]
    Tokio(tokio::task::JoinHandle<()>),
    Host {
        stop: Option<std::sync::mpsc::Sender<()>>,
        exited: tokio::sync::oneshot::Receiver<()>,
        thread: std::thread::JoinHandle<()>,
    },
}

impl RetentionTimer {
    fn is_finished(&self) -> bool {
        match self {
            #[cfg(feature = "provider-openai-codex-responses")]
            Self::Tokio(task) => task.is_finished(),
            Self::Host { thread, .. } => thread.is_finished(),
        }
    }

    fn stop(&mut self) {
        match self {
            #[cfg(feature = "provider-openai-codex-responses")]
            Self::Tokio(task) => task.abort(),
            Self::Host { stop, .. } => drop(stop.take()),
        }
    }

    pub(crate) async fn wait(self) {
        match self {
            #[cfg(feature = "provider-openai-codex-responses")]
            Self::Tokio(task) => {
                let _ = task.await;
            }
            Self::Host { exited, thread, .. } => {
                let _ = exited.await;
                let _ = thread.join();
            }
        }
    }
}

impl<V> State<V> {
    fn clear(&mut self) {
        self.values = HashMap::new();
        self.expires.clear();
        self.bytes = 0;
    }

    fn remove(&mut self, session: &str) -> Option<V> {
        let entry = self.values.remove(session)?;
        self.expires.remove(&entry.id);
        self.bytes -= entry.bytes;
        Some(entry.value)
    }

    fn remove_oldest(&mut self) {
        if let Some((_, session)) = self.expires.pop_first() {
            let entry = self.values.remove(&session).unwrap();
            self.bytes -= entry.bytes;
        }
    }

    fn expire(&mut self, now: Instant) {
        while self
            .expires
            .first_key_value()
            .is_some_and(|(id, _)| id.0 <= now)
        {
            self.remove_oldest();
        }
    }

    fn stop_if_empty(&mut self) -> Option<RetentionTimer> {
        if !self.values.is_empty() {
            return None;
        }
        self.values = HashMap::new();
        self.reaper.take().map(|mut reaper| {
            reaper.task.stop();
            reaper.task
        })
    }
}

impl<V: Send + 'static> RetainedSessions<V> {
    #[cfg(feature = "provider-openai-codex-responses")]
    pub(crate) fn is_empty(&self) -> bool {
        self.state.lock().unwrap().values.is_empty()
    }

    pub(crate) fn new(capacity: usize, max_bytes: usize, ttl: Duration, clock: Clock) -> Self {
        Self {
            state: Mutex::new(State {
                values: HashMap::new(),
                expires: BTreeMap::new(),
                next: 0,
                bytes: 0,
                reaper: None,
            }),
            capacity,
            max_bytes,
            ttl,
            clock,
        }
    }

    /// Replace the previous live entry. Evict the oldest writes first. The
    /// accounting covers session key and value payload bytes.
    pub(crate) fn insert(
        self: &Arc<Self>,
        session: Arc<str>,
        value: V,
        value_bytes: usize,
    ) -> Option<V> {
        let mut state = self.state.lock().unwrap();
        let now = Instant::now();
        state.expire(now);
        let previous = state.remove(&session);
        let bytes = session.len().saturating_add(value_bytes);
        if bytes > self.max_bytes {
            state.stop_if_empty();
            return previous;
        }
        while state.values.len() >= self.capacity || state.bytes > self.max_bytes - bytes {
            state.remove_oldest();
        }
        let id = (now + self.ttl, state.next);
        state.next += 1;
        state.expires.insert(id, session.clone());
        state.values.insert(session, Entry { value, id, bytes });
        state.bytes += bytes;
        if state
            .reaper
            .as_ref()
            .is_none_or(|reaper| reaper.task.is_finished())
        {
            state.reaper = self.spawn_reaper(now);
            if state.reaper.is_none() {
                // If the host can't start a timer, keep serving requests
                // without retaining entries past their lifetime.
                state.clear();
            }
        }
        previous
    }

    #[cfg(feature = "provider-openai-codex-responses")]
    pub(crate) fn contains(&self, session: &str) -> bool {
        let mut state = self.state.lock().unwrap();
        state.expire(Instant::now());
        state.values.contains_key(session)
    }

    fn spawn_reaper(self: &Arc<Self>, started: Instant) -> Option<Reaper> {
        let cache = Arc::downgrade(self);
        let marker = Arc::new(());
        let running_marker = marker.clone();
        let task = match self.clock {
            #[cfg(feature = "provider-openai-codex-responses")]
            Clock::Tokio => RetentionTimer::Tokio(tokio::spawn(async move {
                while let Some(cache) = cache.upgrade() {
                    let Some(deadline) = cache.next_expiry(&running_marker, Instant::now()) else {
                        break;
                    };
                    drop(cache);
                    tokio::time::sleep_until(deadline).await;
                }
            })),
            Clock::Host => {
                let (stop, wake) = std::sync::mpsc::channel();
                let (exit, exited) = tokio::sync::oneshot::channel();
                let host_start = std::time::Instant::now();
                let thread = std::thread::Builder::new()
                    .name("opi-faux-cache-expiry".into())
                    .spawn(move || {
                        while let Some(cache) = cache.upgrade() {
                            let now = started + host_start.elapsed();
                            let Some(deadline) = cache.next_expiry(&running_marker, now) else {
                                break;
                            };
                            drop(cache);
                            if let Err(std::sync::mpsc::RecvTimeoutError::Disconnected) =
                                wake.recv_timeout(deadline.saturating_duration_since(now))
                            {
                                break;
                            }
                        }
                        let _ = exit.send(());
                    })
                    .ok()?;
                RetentionTimer::Host {
                    stop: Some(stop),
                    exited,
                    thread,
                }
            }
        };
        Some(Reaper { marker, task })
    }

    fn next_expiry(&self, marker: &Arc<()>, now: Instant) -> Option<Instant> {
        let mut state = self.state.lock().unwrap();
        if !Arc::ptr_eq(&state.reaper.as_ref()?.marker, marker) {
            return None;
        }
        state.expire(now);
        if let Some((id, _)) = state.expires.first_key_value() {
            Some(id.0)
        } else {
            state.values = HashMap::new();
            state.reaper = None;
            None
        }
    }

    /// Purge the selected live values and initiate timer release when empty.
    /// The caller can await the returned task as part of its cleanup barrier.
    pub(crate) fn cleanup(&self, session: Option<&str>) -> (usize, Option<RetentionTimer>) {
        let mut state = self.state.lock().unwrap();
        state.expire(Instant::now());
        let removed = if let Some(session) = session {
            usize::from(state.remove(session).is_some())
        } else {
            let count = state.values.len();
            state.clear();
            count
        };
        (removed, state.stop_if_empty())
    }
}

impl<V> Drop for RetainedSessions<V> {
    fn drop(&mut self) {
        if let Some(mut reaper) = self.state.get_mut().unwrap().reaper.take() {
            reaper.task.stop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn count_and_bytes_bound_retained_values() {
        let cache = Arc::new(RetainedSessions::new(
            3,
            12,
            Duration::from_secs(300),
            Clock::Host,
        ));
        let released = |key: &'static str, bytes| {
            let value = Arc::new(());
            let witness = Arc::downgrade(&value);
            assert!(cache.insert(key.into(), value, bytes).is_none());
            witness
        };
        let first = released("a", 2);
        let second = released("b", 2);
        let third = released("c", 2);
        let fourth = released("d", 2);
        assert!(
            first.upgrade().is_none(),
            "count limit evicts the first write at equal times"
        );
        let fifth = released("e", 8);
        assert!(second.upgrade().is_none() && third.upgrade().is_none());
        assert!(fourth.upgrade().is_some() && fifth.upgrade().is_some());
        assert!(released("oversize", 12).upgrade().is_none());

        let (count, timer) = cache.cleanup(None);
        assert_eq!(count, 2);
        timer.unwrap().wait().await;
        assert!(fourth.upgrade().is_none() && fifth.upgrade().is_none());
        let state = cache.state.lock().unwrap();
        assert!(state.reaper.is_none() && state.values.is_empty() && state.expires.is_empty());
        assert_eq!(state.bytes, 0);
    }

    #[test]
    fn host_expiry_releases_values_without_a_runtime_or_a_cache_read() {
        let cache = Arc::new(RetainedSessions::new(
            2,
            20,
            Duration::from_millis(25),
            Clock::Host,
        ));
        let value = Arc::new(());
        let witness = Arc::downgrade(&value);
        cache.insert("a".into(), value, 0);
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while witness.upgrade().is_some() {
            assert!(
                std::time::Instant::now() < deadline,
                "idle values must expire without another call"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let state = cache.state.lock().unwrap();
        assert!(state.reaper.is_none() && state.expires.is_empty());
    }

    #[cfg(feature = "provider-openai-codex-responses")]
    #[tokio::test(start_paused = true)]
    async fn tokio_expiry_releases_values_without_a_cache_read() {
        let ttl = Duration::from_secs(300);
        let cache = Arc::new(RetainedSessions::new(2, 20, ttl, Clock::Tokio));
        let value = Arc::new(());
        let witness = Arc::downgrade(&value);
        cache.insert("codex".into(), value, 0);
        tokio::time::advance(ttl - Duration::from_millis(1)).await;
        assert!(witness.upgrade().is_some());
        tokio::time::advance(Duration::from_millis(2)).await;
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        assert!(witness.upgrade().is_none() && cache.state.lock().unwrap().reaper.is_none());
    }

    #[tokio::test]
    async fn selective_cleanup_joins_old_timer_without_affecting_reopened_session() {
        let cache = Arc::new(RetainedSessions::new(
            2,
            20,
            Duration::from_secs(300),
            Clock::Host,
        ));
        cache.insert("a".into(), (), 0);
        cache.insert("b".into(), (), 0);
        let (count, task) = cache.cleanup(Some("a"));
        assert_eq!(count, 1);
        assert!(task.is_none());
        let (count, task) = cache.cleanup(None);
        assert_eq!(count, 1);
        cache.insert("a".into(), (), 0);
        task.unwrap().wait().await;
        assert_eq!(cache.state.lock().unwrap().values.len(), 1);
        let (_, task) = cache.cleanup(None);
        task.unwrap().wait().await;
    }
}
