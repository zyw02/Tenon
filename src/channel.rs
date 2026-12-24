use std::collections::{BTreeMap, VecDeque};

/// FIFO within each active group. A newly active group joins the back.
/// No group can add a second position by submitting more work.
pub(crate) struct RoundRobin<K, T> {
    pub(crate) turn: VecDeque<K>,
    pub(crate) queues: BTreeMap<K, VecDeque<T>>,
}

impl<K: Ord + Clone, T> Default for RoundRobin<K, T> {
    fn default() -> Self {
        Self {
            turn: VecDeque::new(),
            queues: BTreeMap::new(),
        }
    }
}

impl<K: Ord + Clone, T> RoundRobin<K, T> {
    pub(crate) fn push(&mut self, flow: K, value: T) {
        self.queues
            .entry(flow.clone())
            .or_insert_with(|| {
                self.turn.push_back(flow);
                VecDeque::new()
            })
            .push_back(value);
    }

    pub(crate) fn pop_if(&mut self, mut eligible: impl FnMut(&K, &mut T) -> bool) -> Option<T> {
        for _ in 0..self.turn.len() {
            let flow = self.turn.pop_front().expect("active group");
            let queue = self.queues.get_mut(&flow).expect("active group");
            let item = eligible(&flow, queue.front_mut().expect("nonempty"))
                .then(|| queue.pop_front().unwrap());
            if queue.is_empty() {
                self.queues.remove(&flow);
            } else {
                self.turn.push_back(flow);
            }
            if item.is_some() {
                return item;
            }
        }
        None
    }

    #[cfg(feature = "transport")]
    pub(crate) fn remove(&mut self, flow: &K, matches: impl Fn(&T) -> bool) -> Option<T> {
        let queue = self.queues.get_mut(flow)?;
        let at = queue.iter().position(matches)?;
        let value = queue.remove(at);
        if queue.is_empty() {
            self.queues.remove(flow);
            self.turn.retain(|g| g != flow);
        }
        value
    }
}
