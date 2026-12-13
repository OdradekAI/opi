//! One producer and one reader for the unbounded chat event queue.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker, ready};

use tokio::task::coop;

use super::Event;

struct Mailbox {
    reader_alive: AtomicBool,
    state: Mutex<State>,
}

struct State {
    pending: VecDeque<Event>,
    waiter: Option<Waker>,
    producer_alive: bool,
}

pub(super) struct Sender(Arc<Mailbox>);
pub(super) struct Receiver(Arc<Mailbox>);

pub(super) fn channel() -> (Sender, Receiver) {
    let mailbox = Arc::new(Mailbox {
        reader_alive: AtomicBool::new(true),
        state: Mutex::new(State {
            pending: VecDeque::new(),
            waiter: None,
            producer_alive: true,
        }),
    });
    (Sender(mailbox.clone()), Receiver(mailbox))
}

impl Sender {
    pub(super) fn is_closed(&self) -> bool {
        !self.0.reader_alive.load(Ordering::Acquire)
    }

    pub(super) fn send(&self, event: Event) {
        let waiter = {
            let mut state = self.0.state.lock().expect("chat event queue");
            if self.is_closed() {
                return;
            }
            state.pending.push_back(event);
            state.waiter.take()
        };
        if let Some(waiter) = waiter {
            waiter.wake();
        }
    }
}

impl Drop for Sender {
    fn drop(&mut self) {
        let waiter = {
            let mut state = self.0.state.lock().expect("chat event queue");
            state.producer_alive = false;
            state.waiter.take()
        };
        if let Some(waiter) = waiter {
            waiter.wake();
        }
    }
}

impl Receiver {
    pub(super) fn poll_recv(&mut self, cx: &mut Context<'_>) -> Poll<Option<Event>> {
        let budget = ready!(coop::poll_proceed(cx));
        let waiter = cx.waker().clone();
        let mut state = self.0.state.lock().expect("chat event queue");
        if let Some(event) = state.pending.pop_front() {
            // Release allocations from an unread backlog after it drains.
            if state.pending.is_empty() && state.pending.capacity() > 32 {
                state.pending.shrink_to(4);
            }
            budget.made_progress();
            return Poll::Ready(Some(event));
        }
        if !state.producer_alive {
            budget.made_progress();
            return Poll::Ready(None);
        }
        if state
            .waiter
            .as_ref()
            .is_none_or(|current| !current.will_wake(&waiter))
        {
            let previous = state.waiter.replace(waiter);
            drop(state);
            drop(previous);
        }
        Poll::Pending
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        let closed = {
            let mut state = self.0.state.lock().expect("chat event queue");
            self.0.reader_alive.store(false, Ordering::Release);
            (std::mem::take(&mut state.pending), state.waiter.take())
        };
        drop(closed);
    }
}
