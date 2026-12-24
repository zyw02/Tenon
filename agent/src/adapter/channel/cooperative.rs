//! Sync and async roots share the same indexed dispatch queue. A nested
//! callback borrows its existing root and waits only for a busy destination.
use super::*;
use aios_kernel::transport::QueueTicket;
use tokio::sync::Notify;

pub(in crate::adapter) struct Parent {
    pub(in crate::adapter) id: u64,
    pub(in crate::adapter) depth: usize,
    // Distinct lanes already held by this suspended chain on this connection.
    pub(in crate::adapter) held: Vec<Target>,
}

pub(in crate::adapter) struct AsyncPermit {
    gate: Arc<Admission>,
    target: Target,
    pub(in crate::adapter) id: u64,
    pub(in crate::adapter) parent: Option<u64>,
    borrowed: bool,
}

struct Queued<'a> {
    gate: &'a Admission,
    lane: Lane,
    ticket: Option<QueueTicket>,
    ready: Arc<Notify>,
}

impl Drop for Queued<'_> {
    fn drop(&mut self) {
        if let Some(ticket) = self.ticket.take() {
            let mut state = self.gate.state.lock().expect("worker admission");
            let waiter = state
                .queue
                .withdraw(&self.lane, ticket)
                .expect("queued ticket");
            self.gate.unqueue(&mut state, self.lane, waiter.id);
            self.gate.wake_one(state);
        }
    }
}

impl Drop for AsyncPermit {
    fn drop(&mut self) {
        if !self.borrowed {
            let mut state = self.gate.state.lock().expect("worker admission");
            self.gate
                .leave(&mut state, self.target, self.parent.is_none());
            self.gate.wake_one(state);
        }
    }
}

impl Admission {
    fn unqueue(&self, state: &mut State, lane: Lane, id: u64) {
        match lane {
            Lane::Root(target) => self.unqueue_root(state, target),
            Lane::Callback(target) => {
                state
                    .suspended
                    .remove(&(target, id))
                    .expect("suspended callback");
                self.refresh_roots(state);
            }
        }
    }

    /// Find a closed wait set, not just a graph cycle. With multiple slots,
    /// one independently progressing holder can still release the target.
    fn would_cycle(&self, state: &State, target: Target, held: &[Target]) -> bool {
        if !state
            .suspended
            .values()
            .any(|owners| owners.contains(&target))
        {
            return false;
        }
        let edges = || {
            state
                .suspended
                .iter()
                .map(|((t, _), h)| (*t, h.as_slice()))
                .chain(std::iter::once((target, held)))
        };
        let mut blocked: std::collections::BTreeSet<_> = edges()
            .map(|(key, _)| key)
            .filter(|&key| !self.available(state, key))
            .collect();
        while blocked.contains(&target) {
            let mut waiting = BTreeMap::<Target, usize>::new();
            for (key, owners) in edges() {
                if blocked.contains(&key) {
                    for &owner in owners {
                        *waiting.entry(owner).or_default() += 1;
                    }
                }
            }
            let before = blocked.len();
            blocked.retain(|key| waiting.get(key).copied().unwrap_or(0) >= self.width(*key).get());
            if blocked.len() == before {
                return true;
            }
        }
        false
    }

    fn try_grant(
        self: &Arc<Self>,
        state: &mut State,
        target: Target,
        parent: Option<&Parent>,
    ) -> Result<Option<AsyncPermit>> {
        if state.closed {
            return Err("plugin worker is unavailable".into());
        }
        let borrowed = if let Some(parent) = parent {
            if parent.depth >= MAX_DEPTH {
                return Err("plugin callback depth exceeded".into());
            }
            let borrowed = parent.held.contains(&target);
            if !borrowed {
                if !self.available(state, target) {
                    if self.would_cycle(state, target, &parent.held) {
                        return Err("would_deadlock".into());
                    }
                    return Ok(None);
                }
                if !state.suspended.is_empty()
                    && state
                        .suspended
                        .range((target, 0)..=(target, u64::MAX))
                        .next()
                        .is_some()
                {
                    return Ok(None);
                }
            }
            borrowed
        } else {
            if self.would_wait(state, target) {
                return Ok(None);
            }
            false
        };
        let id = state.issue_id()?;
        if !borrowed {
            self.occupy(state, target, parent.is_none());
        }
        Ok(Some(AsyncPermit {
            gate: self.clone(),
            target,
            id,
            parent: parent.map(|p| p.id),
            borrowed,
        }))
    }

    /// Materialise a queued wire payload only on contention.
    pub(in crate::adapter) fn try_async(
        self: &Arc<Self>,
        target: Target,
        parent: Option<&Parent>,
    ) -> Result<Option<AsyncPermit>> {
        let mut state = self.state.lock().expect("worker admission");
        let granted = self.try_grant(&mut state, target, parent)?;
        if granted.is_some() {
            self.wake_one(state);
        }
        Ok(granted)
    }

    pub(in crate::adapter) async fn enter_async(
        self: &Arc<Self>,
        target: Target,
        bytes: usize,
        deadline: Instant,
        parent: Option<Parent>,
    ) -> Result<AsyncPermit> {
        let parent_id = parent.as_ref().map(|p| p.id);
        let (id, mut wait) = {
            let mut state = self.state.lock().expect("worker admission");
            if let Some(permit) = self.try_grant(&mut state, target, parent.as_ref())? {
                self.wake_one(state);
                return Ok(permit);
            }
            if self.limits.queue_capacity == 0 {
                return Err("busy".into());
            }
            let id = state.issue_id()?;
            let ready = Arc::new(Notify::new());
            let waiter = Waiting {
                id,
                wake: Wake::Task(ready.clone()),
            };
            let (lane, ticket) = if let Some(parent) = parent {
                let lane = Lane::Callback(target);
                let ready = self.available(&state, target);
                let ticket = state
                    .queue
                    .try_push(lane, self.width(target), ready, bytes, waiter)
                    .map_err(|_| "queue_full")?;
                state.suspended.insert((target, id), parent.held);
                self.refresh_roots(&mut state);
                (lane, ticket)
            } else {
                let ticket = self.queued_root(&mut state, target, bytes, waiter)?;
                (Lane::Root(target), ticket)
            };
            self.wake_one(state);
            (
                id,
                Queued {
                    gate: self,
                    lane,
                    ticket: Some(ticket),
                    ready,
                },
            )
        };
        let expired = "timed out waiting for plugin worker admission";
        loop {
            tokio::time::timeout_at(deadline.into(), wait.ready.notified())
                .await
                .map_err(|_| expired)?;
            let mut state = self.state.lock().expect("worker admission");
            if state.closed {
                return Err("plugin worker is unavailable".into());
            }
            if Instant::now() >= deadline {
                return Err(expired.into());
            }
            if self.eligible(&state).is_some_and(|next| next.id == id) {
                let entry = state.queue.take_ready().expect("eligible head");
                debug_assert_eq!(entry.id, id);
                wait.ticket = None;
                self.unqueue(&mut state, wait.lane, id);
                self.occupy(&mut state, target, parent_id.is_none());
                self.wake_one(state);
                return Ok(AsyncPermit {
                    gate: self.clone(),
                    target,
                    id,
                    parent: parent_id,
                    borrowed: false,
                });
            }
        }
    }
}

#[test]
fn a_wait_is_rejected_exactly_when_no_release_order_exists_for_three_destinations() {
    // Independent reference: assume every non-waiting owner returns, then
    // enumerate all possible orders in which the others could finish.
    // Production instead reduces a set of blocked *destinations*.
    fn drains(waiting: &[(usize, usize)], capacity: [usize; 3]) -> bool {
        if waiting.is_empty() {
            return true;
        }
        let mut held = [0; 3];
        for &(owner, _) in waiting {
            held[owner] += 1;
        }
        waiting.iter().enumerate().any(|(index, &(_, dest))| {
            if held[dest] >= capacity[dest] {
                return false;
            }
            let mut left = waiting.to_vec();
            left.swap_remove(index);
            drains(&left, capacity)
        })
    }
    let names = [Some("a"), Some("b"), Some("c")];
    let (mut cases, mut refused) = (0, 0);
    for mask in 0..8usize {
        let capacity: [usize; 3] = std::array::from_fn(|i| 1 + ((mask >> i) & 1));
        let owners: Vec<_> = (0..3)
            .flat_map(|i| std::iter::repeat_n(i, capacity[i]))
            .collect();
        let gate = Admission::new(WorkerChannel {
            max_in_flight: owners.len().try_into().unwrap(),
            plugin_limits: (0..3)
                .map(|i| {
                    (
                        names[i].unwrap().to_owned(),
                        capacity[i].try_into().unwrap(),
                    )
                })
                .collect(),
            ..Default::default()
        });
        let mut state = gate.state.lock().unwrap();
        state.running = names.into_iter().zip(capacity).collect();
        for mut assignment in 0..3_usize.pow(owners.len() as u32) {
            let mut waiting = vec![];
            state.suspended.clear();
            for (id, &owner) in owners.iter().enumerate() {
                let choice = assignment % 3;
                assignment /= 3;
                if choice == 0 {
                    continue;
                }
                let dest = (owner + choice) % 3;
                waiting.push((owner, dest));
                cases += 1;
                let deadlock = gate.would_cycle(&state, names[dest], &[names[owner]]);
                assert_eq!(
                    deadlock,
                    !drains(&waiting, capacity),
                    "{capacity:?} {waiting:?}"
                );
                if deadlock {
                    refused += 1;
                    break;
                }
                state
                    .suspended
                    .insert((names[dest], id as u64), vec![names[owner]]);
            }
        }
    }
    assert_eq!((cases, refused), (5992, 288));
}
