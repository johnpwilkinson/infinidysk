//! Import article checks' slots: as many as the first priority level's connections,
//! shared by every import on a [`Client`](crate::Client), given out first come, first
//! served. Slots held when the width changes keep counting against the new width.

use std::collections::VecDeque;
use std::future::poll_fn;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};

/// The slots. A waiter holds nothing until it takes a slot, so a cancelled waiter has
/// nothing to give back: `held` is the only count.
#[derive(Default)]
pub(crate) struct Checks {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    width: usize,
    held: usize,
    /// Waiters in the order they asked, each with the waker of its last poll.
    queue: VecDeque<(u64, Option<Waker>)>,
    next: u64,
}

impl State {
    /// Wakes the oldest waiter when a slot is free for it.
    fn wake_front(&self) {
        if self.held < self.width
            && let Some((_, Some(waker))) = self.queue.front()
        {
            waker.wake_by_ref();
        }
    }
}

impl Checks {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn width(&self) -> usize {
        self.state().width
    }

    /// Sets the width to what `width` returns, called under the slots' lock so the last
    /// of concurrent resizes wins. Slots held stay counted; new ones wait until fewer are
    /// held than the new width.
    pub(crate) fn resize(&self, width: impl FnOnce() -> usize) {
        let mut state = self.state();
        state.width = width();
        state.wake_front();
    }

    /// Waits for a slot behind every earlier waiter.
    pub(crate) async fn acquire(self: &Arc<Self>) -> CheckSlot {
        let mut waiter = Waiter {
            checks: self,
            id: None,
        };
        poll_fn(|cx| waiter.poll(cx)).await
    }
}

/// A place in the queue; dropping it before it takes a slot leaves the queue.
struct Waiter<'a> {
    checks: &'a Arc<Checks>,
    id: Option<u64>,
}

impl Waiter<'_> {
    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<CheckSlot> {
        let mut state = self.checks.state();
        let id = *self.id.get_or_insert_with(|| {
            let id = state.next;
            state.next += 1;
            state.queue.push_back((id, None));
            id
        });
        if state.held < state.width && state.queue.front().is_some_and(|(front, _)| *front == id) {
            state.queue.pop_front();
            state.held += 1;
            self.id = None;
            // Room for more: the next waiter takes it.
            state.wake_front();
            drop(state);
            return Poll::Ready(CheckSlot {
                checks: Arc::clone(self.checks),
            });
        }
        if let Some((_, waker)) = state.queue.iter_mut().find(|(queued, _)| *queued == id) {
            *waker = Some(cx.waker().clone());
        }
        drop(state);
        Poll::Pending
    }
}

impl Drop for Waiter<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.id {
            let mut state = self.checks.state();
            state.queue.retain(|(queued, _)| *queued != id);
            state.wake_front();
        }
    }
}

/// One of the import article checks' slots; see
/// [`Client::check_slot`](crate::Client::check_slot). Dropping it frees the slot.
#[must_use = "the slot is freed when dropped"]
pub struct CheckSlot {
    checks: Arc<Checks>,
}

impl Drop for CheckSlot {
    fn drop(&mut self) {
        let mut state = self.checks.state();
        state.held -= 1;
        state.wake_front();
    }
}
