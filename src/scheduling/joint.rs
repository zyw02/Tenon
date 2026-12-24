//! Optional, process-local reservation across a service and its downstream lanes.
//! Always lock one provider first, then its domain. Never acquire a provider
//! lock while holding the domain lock. Deferred wakes run after both unlock.
use super::{Channels, Replication, ScheduleError, ServicePool};
use crate::message::WakeBatch;
use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex, Weak};
use std::task::Waker;
use std::time::Duration;

type Ticket = u128;

/// A set of existing execution resources shared by one or more providers.
/// Cloning this handle shares the same counters across scopes and revisions.
/// A lane represents a local permit budget, not a remote process or a thread.
#[derive(Clone)]
pub struct ExecutionLanes(Arc<Mutex<Domain>>);

struct Domain {
    next: Ticket,
    lanes: Vec<Lane>,
}

struct Lane {
    limit: usize,
    used: usize,
    // One entry per blocked provider activation, independent of queue depth.
    waiters: BTreeMap<Ticket, Weak<ServicePool>>,
}

impl Lane {
    fn available(&self, own: Option<Ticket>) -> bool {
        self.used < self.limit
            && self
                .waiters
                .first_key_value()
                .is_none_or(|(&k, _)| Some(k) == own)
    }

    fn notify(&self, wakes: &mut WakeBatch) {
        if self.used < self.limit
            && let Some((_, p)) = self.waiters.first_key_value()
            && let Some(pool) = p.upgrade()
        {
            wakes.push(Waker::from(pool));
        }
    }
}

impl ExecutionLanes {
    /// Each nonzero capacity corresponds to a zero-based lane number.
    pub fn new(limits: impl IntoIterator<Item = NonZeroUsize>) -> Result<Self, ScheduleError> {
        let lanes: Vec<_> = limits
            .into_iter()
            .map(|n| Lane {
                limit: n.get(),
                used: 0,
                waiters: BTreeMap::new(),
            })
            .collect();
        if lanes.is_empty() {
            return Err(ScheduleError::InvalidConfiguration);
        }
        Ok(Self(Arc::new(Mutex::new(Domain { next: 0, lanes }))))
    }

    /// Includes reserved handoffs until the waiter runs or drops its call.
    pub fn in_flight(&self, lane: usize) -> Option<usize> {
        self.0
            .lock()
            .expect("execution lanes")
            .lanes
            .get(lane)
            .map(|r| r.used)
    }
}

#[derive(Clone)]
pub(super) struct Placement {
    group: ExecutionLanes,
    lanes: Arc<[usize]>,
}

impl Channels {
    pub(crate) fn place(
        &mut self,
        name: &'static str,
        group: &ExecutionLanes,
        ids: &[usize],
    ) -> Result<(), ScheduleError> {
        let n = group.0.lock().expect("execution lanes").lanes.len();
        if ids.is_empty() || ids.iter().any(|&i| i >= n) || self.placements.contains_key(name) {
            return Err(ScheduleError::InvalidConfiguration);
        }
        self.placements.insert(
            name,
            Placement {
                group: group.clone(),
                lanes: ids.into(),
            },
        );
        Ok(())
    }

    pub(crate) fn attach(
        &self,
        name: &'static str,
        pool: Option<&Arc<ServicePool>>,
    ) -> Result<(), ScheduleError> {
        let Some(placement) = self.placements.get(name) else {
            return Ok(());
        };
        let pool = pool.ok_or(ScheduleError::InvalidConfiguration)?;
        if pool.policy.replication == Replication::Keyed || pool.policy.elastic() {
            return Err(ScheduleError::Unsupported);
        }
        if pool.policy.replicas() != placement.lanes.len() {
            return Err(ScheduleError::InvalidConfiguration);
        }
        pool.attach(Joint {
            placement: placement.clone(),
            owner: Arc::downgrade(pool),
            ticket: None,
            cost: vec![0; placement.lanes.len()].into_boxed_slice(),
            cursor: 0,
        });
        Ok(())
    }
}

/// Pure ranking of already admissible choices. One sample per replica is
/// enough to start. Unmeasured idle replicas get an initial observation.
/// Load is a predictor only. It cannot raise or release a permit limit.
fn choose(
    loads: &[usize],
    costs: &[u64],
    cursor: usize,
    eligible: impl Fn(usize) -> bool,
) -> Option<usize> {
    (0..loads.len())
        .map(|off| (cursor + off) % loads.len())
        .filter(|&i| eligible(i))
        .min_by_key(|&i| {
            let predicted = match (costs[i], loads[i]) {
                (0, 0) => 0,
                (0, _) => u128::MAX,
                (ns, active) => u128::from(ns) * (active as u128 + 1),
            };
            (predicted, loads[i])
        })
}

pub(super) struct Joint {
    placement: Placement,
    owner: Weak<ServicePool>,
    ticket: Option<Ticket>,
    cost: Box<[u64]>,
    cursor: usize,
}

impl Joint {
    /// Some(wakes) means a request is already in the bounded service queue.
    /// A failed immediate try never creates a subscription or holds a lane.
    pub(super) fn reserve(
        &mut self,
        loads: &[usize],
        limit: usize,
        wakes: Option<&mut WakeBatch>,
    ) -> Option<usize> {
        let mut d = self.placement.group.0.lock().expect("execution lanes");
        let ids = &self.placement.lanes;
        let selected = choose(loads, &self.cost, self.cursor, |slot| {
            loads[slot] < limit && d.lanes[ids[slot]].available(self.ticket)
        });
        if let Some(slot) = selected {
            let lane = &mut d.lanes[ids[slot]];
            // The host owns both counters. Never run policy or plugin code
            // between this authoritative recheck and the reservation.
            assert!(loads[slot] < limit && lane.available(self.ticket));
            lane.used += 1;
            self.cursor = (slot + 1) % loads.len();
            if let Some(id) = self.ticket.take() {
                Self::detach(ids, &mut d, id, wakes.expect("queued grant"));
            }
        } else if wakes.is_some() && loads.iter().any(|&n| n < limit) {
            let id = *self.ticket.get_or_insert_with(|| {
                d.next += 1;
                d.next
            });
            for (slot, &lane) in ids.iter().enumerate() {
                if loads[slot] < limit {
                    d.lanes[lane]
                        .waiters
                        .entry(id)
                        .or_insert_with(|| self.owner.clone());
                }
            }
        }
        selected
    }

    fn detach(ids: &[usize], d: &mut Domain, id: Ticket, wakes: &mut WakeBatch) {
        for &i in ids {
            let lane = &mut d.lanes[i];
            let head = lane
                .waiters
                .first_key_value()
                .is_some_and(|(&k, _)| k == id);
            if lane.waiters.remove(&id).is_some() && head {
                lane.notify(wakes);
            }
        }
    }

    pub(super) fn withdraw(&mut self, wakes: &mut WakeBatch) {
        if let Some(id) = self.ticket.take() {
            let mut d = self.placement.group.0.lock().expect("execution lanes");
            Self::detach(&self.placement.lanes, &mut d, id, wakes);
        }
    }

    pub(super) fn release(&mut self, slot: usize, wakes: &mut WakeBatch) {
        let mut d = self.placement.group.0.lock().expect("execution lanes");
        let lane = &mut d.lanes[self.placement.lanes[slot]];
        lane.used = lane.used.checked_sub(1).expect("live execution lane");
        // The returning service runs its own distribution under its lock.
        if !lane
            .waiters
            .first_key_value()
            .is_some_and(|(_, p)| p.ptr_eq(&self.owner))
        {
            lane.notify(wakes);
        }
    }

    pub(super) fn observe(&mut self, slot: usize, elapsed: Duration) {
        let sample = elapsed.as_nanos().clamp(1, u64::MAX as u128);
        let old = u128::from(self.cost[slot]);
        // EWMA with 1/8 new weight. Only completed invocations participate.
        self.cost[slot] = if old == 0 {
            sample
        } else {
            (7 * old + sample + 4) / 8
        } as u64;
    }
}
