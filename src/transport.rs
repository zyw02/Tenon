//! Host-side waiting queues for request/reply adapters. No executor, codec,
//! thread, source of time or plugin-visible API is required by the queue.
use crate::channel::RoundRobin;

mod dispatch;
pub use dispatch::{DispatchQueue, QueueTicket};

/// Requests for one destination are ordered. A blocked destination does not
/// prevent the next eligible destination from being served.
pub struct RequestQueue<K, T> {
    pending: RoundRobin<K, (usize, T)>,
    capacity: usize,
    budget: usize,
    count: usize,
    bytes: usize,
}

impl<K: Clone + Ord, T> RequestQueue<K, T> {
    pub fn new(capacity: usize, budget: usize) -> Self {
        Self {
            pending: RoundRobin::default(),
            capacity,
            budget,
            count: 0,
            bytes: 0,
        }
    }

    /// Reject without changing the queue or either counter.
    pub fn try_push(&mut self, target: K, bytes: usize, item: T) -> Result<(), T> {
        let Some((count, charged)) =
            crate::rules::enqueue(self.count, self.capacity, self.bytes, bytes, self.budget)
        else {
            return Err(item);
        };
        self.pending.push(target, (bytes, item));
        self.count = count;
        self.bytes = charged;
        Ok(())
    }

    /// Look for a runnable head without changing the turn order.
    pub fn next_eligible(&self, available: impl Fn(&K) -> bool) -> Option<&T> {
        self.pending
            .turn
            .iter()
            .find(|key| available(key))
            .and_then(|key| self.pending.queues[key].front())
            .map(|(_, item)| item)
    }

    /// Grant one turn, keeping FIFO order for each destination.
    pub fn take(&mut self, target: &K) -> Option<T> {
        let (bytes, item) = self.pending.pop_if(|key, _| key == target)?;
        self.release(bytes);
        Some(item)
    }

    /// Remove one waiting request without consuming its destination's turn.
    pub fn withdraw(&mut self, target: &K, matches: impl Fn(&T) -> bool) -> Option<T> {
        let (bytes, item) = self.pending.remove(target, |(_, item)| matches(item))?;
        self.release(bytes);
        Some(item)
    }

    fn release(&mut self, bytes: usize) {
        self.count -= 1;
        self.bytes -= bytes;
    }

    pub fn waiting(&self) -> usize {
        self.count
    }
    pub fn queued_bytes(&self) -> usize {
        self.bytes
    }

    /// For transport shutdown, not scheduling order.
    pub fn iter(&self) -> impl Iterator<Item = &T> {
        self.pending.queues.values().flatten().map(|(_, item)| item)
    }
}
