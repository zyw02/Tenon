//! Each provider activation owns its flights for a fixed routing contract.
//! Delivery and transfer validate the namespace, service, and deployment
//! target against that contract before entering this table. Only the
//! application key and binding generation can vary within the activation.
use super::*;
use plugin_sdk::affinity::{InvocationHold, Retirement};
use std::{
    num::NonZeroU64,
    sync::atomic::{AtomicBool, Ordering},
};
use tokio::sync::watch;

type Key = (String, NonZeroU64);

#[derive(Default)]
struct Group {
    calls: usize,
    // Installed only once a durable freeze has been confirmed.
    closing: Option<watch::Sender<()>>,
}

#[derive(Default)]
pub(super) struct Flights {
    retiring: AtomicBool,
    local: Mutex<Admissions>,
}

#[derive(Default)]
struct Admissions {
    groups: BTreeMap<Key, Group>,
    // Set only after this exact activation was permanently sealed at the
    // authority and its last ownership left. Never implied by a local zero.
    closed: bool,
    seal: Option<Retirement>,
}

struct Pin {
    flights: Arc<Flights>,
    key: Key,
}

impl Flights {
    pub(super) fn retire(&self) -> bool {
        !self.retiring.swap(true, Ordering::AcqRel)
    }

    pub(super) fn retiring(&self) -> bool {
        self.retiring.load(Ordering::Acquire)
    }

    // Sampling and closing must share the lock with pin(). Either a caller
    // is counted here, or it cannot start a new directory read. A delayed
    // nonempty receipt must never reopen a completed retirement.
    pub(super) fn confirm(&self, report: &Retirement) -> usize {
        let mut local = lock(&self.local);
        if !local.closed {
            local.seal = Some(report.clone());
            local.closed =
                rules::retirement_closed(false, report.active, report.draining, report.ready);
        }
        local.groups.values().map(|v| v.calls).sum()
    }

    pub(super) fn retirement(&self, instance: InstanceId) -> super::provider::RetirementStatus {
        let local = lock(&self.local);
        super::provider::RetirementStatus {
            instance,
            retiring: self.retiring(),
            seal: local.seal.clone(),
            bound_calls: local.groups.values().map(|v| v.calls).sum(),
            admission_closed: local.closed,
        }
    }

    // A request which can see Active must be visible here *before* it
    // starts its directory read. A pin lives through queueing, execution
    // and destruction of an image future even if the RPC was cancelled.
    pub(super) fn pin(self: &Arc<Self>, binding: &Binding) -> Result<InvocationHold> {
        let key = (binding.key.key.clone(), binding.generation);
        let mut local = lock(&self.local);
        if local.closed {
            return Err(AffinityError::Stale.into());
        }
        let group = local.groups.entry(key.clone()).or_default();
        if group.closing.is_some() {
            return Err(AffinityError::InTransition.into());
        }
        group.calls = group
            .calls
            .checked_add(1)
            .ok_or(AffinityError::Unavailable)?;
        Ok(InvocationHold::new(Pin {
            flights: self.clone(),
            key,
        }))
    }

    // After freeze, later reads cannot see Active(g). Seal the current
    // group to avoid starvation under a stream of stale retries. Every
    // waiter observes the same sender closing, including after cancellation.
    pub(super) async fn quiesce(&self, binding: &Binding) {
        let mut idle = {
            let mut local = lock(&self.local);
            let Some(group) = local
                .groups
                .get_mut(&(binding.key.key.clone(), binding.generation))
            else {
                return;
            };
            group
                .closing
                .get_or_insert_with(|| watch::channel(()).0)
                .subscribe()
        };
        let _ = idle.changed().await;
    }
}

impl Drop for Pin {
    fn drop(&mut self) {
        let mut local = lock(&self.flights.local);
        let group = local
            .groups
            .get_mut(&self.key)
            .expect("live binding admission");
        group.calls -= 1;
        if group.calls == 0 {
            let completed = local.groups.remove(&self.key);
            drop(local);
            drop(completed);
        }
    }
}

impl Phase {
    pub(super) fn destination<'a>(&'a self, expected: &'a Binding) -> &'a InstanceId {
        match self {
            Self::Prepare => &expected.instance,
            Self::Commit(id) => id,
        }
    }

    pub(super) fn receipt(&self, expected: &Binding) -> Result<BindingState> {
        Ok(match self {
            Self::Prepare if expected.generation == NonZeroU64::MAX => {
                return Err(AffinityError::Exhausted.into());
            }
            Self::Prepare => BindingState::Ready(expected.clone()),
            Self::Commit(id) => BindingState::Active(expected.successor(id.clone())?),
        })
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use plugin_sdk::affinity::BindingKey;

    fn binding(key: &str, generation: u64) -> Binding {
        Binding {
            key: BindingKey {
                key: key.into(),
                isolation: "one".into(),
                target: "service".into(),
                service: "x@1".into(),
            },
            instance: InstanceId::from_host("old".into()),
            generation: generation.try_into().unwrap(),
        }
    }

    fn inventory(active: u64, draining: u64, ready: u64) -> Retirement {
        Retirement {
            instance: InstanceId::from_host("old".into()),
            active,
            draining,
            ready,
        }
    }

    #[test]
    fn empty_seal_prevents_late_reads_but_preserves_earlier_pins() {
        let flights = Arc::new(Flights::default());
        let b = binding("late", 1);
        flights.retire();
        for previous in [
            inventory(1, 0, 0),
            inventory(0, 1, 0),
            inventory(0, 0, 1),
            inventory(u64::MAX, 1, 0),
        ] {
            assert_eq!(flights.confirm(&previous), 0);
            let status = flights.retirement(previous.instance.clone());
            assert_eq!(status.seal.as_ref(), Some(&previous));
            assert!(!status.admission_closed);
            drop(flights.pin(&b).unwrap());
        }
        let pre_close_read = flights.pin(&b).unwrap();
        let delivered = pre_close_read.clone();
        let empty = inventory(0, 0, 0);
        assert_eq!(flights.confirm(&empty), 1);
        let status = flights.retirement(empty.instance.clone());
        assert!(status.admission_closed);
        assert_eq!(status.bound_calls, 1);
        drop(pre_close_read);
        assert!(flights.pin(&b).is_err());
        assert_eq!(flights.confirm(&empty), 1);
        drop(delivered);
        assert_eq!(flights.retirement(empty.instance.clone()).bound_calls, 0);
        assert_eq!(flights.confirm(&empty), 0);
        assert_eq!(flights.confirm(&inventory(1, 0, 0)), 0);
        assert_eq!(flights.retirement(empty.instance.clone()).seal, Some(empty));
        assert!(flights.pin(&binding("new", 2)).is_err());
        assert!(lock(&flights.local).groups.is_empty());
    }

    #[tokio::test]
    async fn only_the_last_owner_poll_completes_all_barriers_and_reclaims_the_group() {
        let flights = Arc::new(Flights::default());
        let b = binding("hot", 1);
        let a = flights.pin(&b).unwrap();
        let retained_by_image = a.clone();
        let other = flights.pin(&b).unwrap();
        let first = flights.quiesce(&b);
        let second = flights.quiesce(&b);
        tokio::pin!(first, second);
        tokio::select! {
            biased;
            _ = &mut first => panic!("live call passed the first barrier"),
            _ = &mut second => panic!("live call passed the second barrier"),
            _ = std::future::ready(()) => {},
        }
        assert!(flights.pin(&b).is_err());
        drop(a);
        drop(other);
        assert_eq!(lock(&flights.local).groups.len(), 1);
        let newer = flights.pin(&binding("hot", 2)).unwrap();
        let unrelated = flights.pin(&binding("cold", 1)).unwrap();
        tokio::select! {
            biased;
            _ = &mut first => panic!("waiting caller was cancelled but the image still runs"),
            _ = &mut second => panic!("the image can still write"),
            _ = std::future::ready(()) => {},
        }
        drop(retained_by_image);
        tokio::time::timeout(Duration::from_secs(1), async {
            tokio::join!(first, second);
        })
        .await
        .unwrap();
        assert_eq!(lock(&flights.local).groups.len(), 2);
        drop((newer, unrelated));
        assert!(lock(&flights.local).groups.is_empty());
    }

    #[tokio::test]
    async fn empty_and_cancelled_waits_do_not_leave_per_key_state() {
        let flights = Arc::new(Flights::default());
        for sequence in 1..=512 {
            let old = binding("moving", sequence);
            flights.quiesce(&old).await;
            let call = flights.pin(&old).unwrap();
            tokio::select! {
                biased;
                _ = flights.quiesce(&old) => panic!("cancelled too late"),
                _ = std::future::ready(()) => {},
            }
            assert!(flights.pin(&old).is_err());
            drop(call);
            assert!(lock(&flights.local).groups.is_empty());
        }
    }
}
