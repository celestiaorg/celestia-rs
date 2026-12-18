//! The bound on peer messages that wait for the state machine.
//!
//! Go sends each peer message into `peerMsgQueue`, a channel of
//! `msgQueueSize` (`consensus/state.go`), and the send blocks while the
//! channel is full: the peer's receive routine waits, so a peer that sends
//! faster than the state machine works is slowed down, and the queue does
//! not grow. Here the state machine's input channel also carries the
//! propagation reactor's outputs, which the consensus thread can emit
//! itself (`propose_block`). Those must never wait for the consensus
//! thread, so only peer messages take a [`QueueSlot`], and the channel
//! itself stays unbounded.

use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

/// Counts the peer messages in the state machine's input channel.
#[derive(Debug)]
pub(crate) struct PeerQueue {
    capacity: usize,
    state: Mutex<State>,
    space: Condvar,
}

#[derive(Debug)]
struct State {
    queued: usize,
    closed: bool,
}

impl PeerQueue {
    /// A queue with room for `capacity` peer messages (at least 1).
    pub(crate) fn new(capacity: usize) -> Arc<Self> {
        Arc::new(Self {
            capacity: capacity.max(1),
            state: Mutex::new(State {
                queued: 0,
                closed: false,
            }),
            space: Condvar::new(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A slot if one is free now.
    pub(crate) fn try_acquire(self: &Arc<Self>) -> Option<QueueSlot> {
        let mut state = self.lock();
        self.take(&mut state)
    }

    /// Waits for a free slot. `None` once the queue is closed.
    pub(crate) fn acquire(self: &Arc<Self>) -> Option<QueueSlot> {
        let mut state = self.lock();
        loop {
            if state.closed {
                return None;
            }
            if let Some(slot) = self.take(&mut state) {
                return Some(slot);
            }
            state = self
                .space
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn take(self: &Arc<Self>, state: &mut State) -> Option<QueueSlot> {
        if state.closed || state.queued >= self.capacity {
            return None;
        }
        state.queued += 1;
        Some(QueueSlot(Some(self.clone())))
    }

    /// Wakes every waiting sender and refuses new slots: the state machine
    /// stopped, or the reactor got a new input channel.
    pub(crate) fn close(&self) {
        self.lock().closed = true;
        self.space.notify_all();
    }

    fn release(&self) {
        let mut state = self.lock();
        assert!(state.queued > 0, "released a slot that was not taken");
        state.queued -= 1;
        drop(state);
        self.space.notify_one();
    }
}

/// A peer message's place in the state machine's queue. Dropping the input
/// that holds it, after the state machine handled it, frees the place.
#[derive(Debug)]
pub struct QueueSlot(Option<Arc<PeerQueue>>);

impl QueueSlot {
    /// A slot outside any queue, for an input that a test or a local
    /// caller builds.
    #[must_use]
    pub fn detached() -> Self {
        Self(None)
    }
}

impl Drop for QueueSlot {
    fn drop(&mut self) {
        if let Some(queue) = self.0.take() {
            queue.release();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    use super::*;

    /// A full queue refuses a slot until one is dropped.
    #[test]
    fn a_full_queue_frees_a_slot_when_one_is_dropped() {
        let queue = PeerQueue::new(2);
        let first = queue.try_acquire().unwrap();
        let _second = queue.try_acquire().unwrap();
        assert!(queue.try_acquire().is_none());
        drop(first);
        assert!(queue.try_acquire().is_some());
    }

    /// A sender waits while the queue is full and goes on once a slot is
    /// dropped.
    #[test]
    fn acquire_waits_for_a_dropped_slot() {
        let queue = PeerQueue::new(1);
        let held = queue.try_acquire().unwrap();
        let (done, finished) = mpsc::sync_channel(1);
        let waiter = {
            let queue = queue.clone();
            thread::spawn(move || {
                let slot = queue.acquire();
                done.send(slot.is_some()).unwrap();
            })
        };
        assert!(finished.recv_timeout(Duration::from_millis(200)).is_err());
        drop(held);
        assert!(finished.recv_timeout(Duration::from_secs(5)).unwrap());
        waiter.join().unwrap();
    }

    /// Closing the queue releases a waiting sender without a slot, so a
    /// stopped state machine never leaves a peer's receive task waiting.
    #[test]
    fn close_releases_a_waiting_sender() {
        let queue = PeerQueue::new(1);
        let _held = queue.try_acquire().unwrap();
        let (done, finished) = mpsc::sync_channel(1);
        let waiter = {
            let queue = queue.clone();
            thread::spawn(move || {
                let slot = queue.acquire();
                done.send(slot.is_some()).unwrap();
            })
        };
        assert!(finished.recv_timeout(Duration::from_millis(200)).is_err());
        queue.close();
        assert!(!finished.recv_timeout(Duration::from_secs(5)).unwrap());
        waiter.join().unwrap();
        assert!(queue.try_acquire().is_none());
    }

    /// A detached slot belongs to no queue.
    #[test]
    fn a_detached_slot_frees_nothing() {
        let queue = PeerQueue::new(1);
        let _held = queue.try_acquire().unwrap();
        drop(QueueSlot::detached());
        assert!(queue.try_acquire().is_none());
    }
}
