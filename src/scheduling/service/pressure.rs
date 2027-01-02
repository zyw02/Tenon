//! Waits outside the receiver buffer share a provider budget. Service-line
//! and shared-quota membership are disjoint. All changes and observations
//! are made under the provider lock, with no separate queue or waiter ID.
use super::{
    Admission, Destination, Load, Node, ScheduleError, ServicePool, ServiceSchedule, State,
};
use crate::ProviderSnapshot;

#[derive(Default)]
struct Charge {
    // At most usize::MAX live nodes, each charging at most usize::MAX.
    // Clamp only for display so withdrawals restore the exact remainder.
    total: u128,
    peak: usize,
}

impl Charge {
    fn bytes(&self) -> usize {
        self.total.min(usize::MAX as u128) as usize
    }

    fn add(&mut self, bytes: usize) {
        self.total += bytes as u128;
        self.peak = self.peak.max(self.bytes());
    }

    fn remove(&mut self, bytes: usize) {
        self.total -= bytes as u128;
    }
}

#[derive(Default)]
pub(super) struct Pressure {
    senders: Charge,
    quota: Charge,
    rejected: u64,
}

impl Pressure {
    fn fits(&self, policy: &ServiceSchedule, waiting: usize, bytes: usize) -> bool {
        let (capacity, budget) = policy.sender_limits();
        crate::rules::sender_room(
            waiting,
            capacity.unwrap_or(usize::MAX),
            self.senders.total + self.quota.total,
            bytes,
            budget.map_or(u128::MAX, |n| n as u128),
        )
    }

    fn reject(&mut self) -> ScheduleError {
        self.rejected = self.rejected.saturating_add(1);
        ScheduleError::QueueFull
    }

    pub(super) fn subscribe(&mut self, bytes: usize) {
        self.quota.add(bytes);
    }

    pub(super) fn unsubscribe(&mut self, bytes: usize) {
        self.quota.remove(bytes);
    }
}

impl State {
    fn outside_buffer(&self) -> usize {
        self.load.backpressured.saturating_add(self.shared.len())
    }

    pub(super) fn quota_room(&self, policy: &ServiceSchedule, bytes: usize) -> bool {
        self.pressure.fits(policy, self.outside_buffer(), bytes)
    }

    pub(super) fn reject_subscription(&mut self) -> ScheduleError {
        self.load.rejected = self.load.rejected.saturating_add(1);
        self.pressure.reject()
    }

    pub(super) fn enqueue(
        &mut self,
        policy: &ServiceSchedule,
        bytes: usize,
        callers: Option<&crate::scheduling::Caller<'_>>,
    ) -> Result<Admission, ScheduleError> {
        let waiting = self.outside_buffer();
        let (wait, sender) =
            self.load
                .enqueue_with(policy.queue, bytes, policy.backpressure, |sender| {
                    if sender && !self.pressure.fits(policy, waiting, bytes) {
                        return Err(self.pressure.reject());
                    }
                    match (&self.destination, callers) {
                        (Some(dst), Some(caller)) => dst.register(caller),
                        _ => Ok(None),
                    }
                })?;
        Ok(if sender {
            self.pressure.senders.add(bytes);
            Admission::Sender(wait)
        } else {
            Admission::Queued(wait)
        })
    }
}

impl Node {
    // Used by both handoff and withdrawal. A reserved cancellation returns
    // only its execution slot, since handoff already released the wait.
    pub(super) fn stop_waiting(
        &mut self,
        load: &mut Load,
        pressure: &mut Pressure,
        destination: &Option<Destination>,
    ) {
        let wait = match &mut self.admission {
            Admission::Sender(wait) => {
                load.backpressured -= 1;
                pressure.senders.remove(self.bytes);
                wait
            }
            Admission::Queued(wait) => {
                load.dequeue(self.bytes);
                wait
            }
            Admission::Reserved(_) => return,
        };
        if let Some(ticket) = wait.take() {
            destination.as_ref().expect("nested channel").remove(ticket);
        }
    }
}

impl ServicePool {
    pub(crate) fn snapshot(&self) -> ProviderSnapshot {
        let state = self.state.lock().expect("service queue");
        let pressure = &state.pressure;
        ProviderSnapshot {
            schedule: self.policy,
            load: self.load_locked(&state),
            backpressured_bytes: pressure.senders.bytes(),
            peak_backpressured_bytes: pressure.senders.peak,
            waiting_for_quota_bytes: pressure.quota.bytes(),
            peak_waiting_for_quota_bytes: pressure.quota.peak,
            rejected_senders: pressure.rejected,
        }
    }
}

#[test]
fn replacement_drains_the_original_senders_without_charging_the_new_pool() {
    use crate::{
        CallError, CallOptions, ChannelLimits, KernelBuilder, Manifest, QueueLimits, Scheduling,
        Service, ServiceId, Target,
    };
    use std::{
        future::pending,
        num::NonZeroUsize,
        task::{Context, Poll, Waker},
        time::Duration,
    };

    struct Port;
    impl Service for Port {
        const ID: ServiceId = ServiceId {
            name: "wait.replace",
            major: 1,
        };
        type Api = usize;
    }
    let mut b = KernelBuilder::with_service_channels();
    b.default_service_channel(
        ChannelLimits::new(NonZeroUsize::MIN, QueueLimits::new(1, 4).unwrap())
            .with_sender_limits(Some(1), Some(6)),
    );
    for (id, value) in [("old", 1), ("new", 2)] {
        b.register(
            Manifest::new(id)
                .provides::<Port>(0)
                .scheduling(Scheduling::SINGLE),
            move |ctx| ctx.publish::<Port>(Box::new(value)),
        )
        .unwrap();
    }
    let k = b.build();
    k.set_target("app", Target::from_ids(&["old"])).unwrap();
    let p = k.service::<Port>("app").unwrap();
    // Keep only a diagnostic handle to the original pool across publication.
    let old = p.pool.as_ref().unwrap().upgrade().unwrap();
    let mut cx = Context::from_waker(Waker::noop());
    let mut held = Box::pin(p.call_async::<()>(|_, _| Box::pin(pending())));
    assert!(held.as_mut().poll(&mut cx).is_pending());
    let mut waits = [4, 6].map(|n| {
        Box::pin(
            p.call_async_with::<()>(CallOptions::default().with_payload_bytes(n), |_, _| {
                panic!("retired sender entered")
            }),
        )
    });
    for wait in &mut waits {
        assert!(wait.as_mut().poll(&mut cx).is_pending());
    }
    let s = old.snapshot();
    assert_eq!(
        (s.load.running, s.load.queued_bytes, s.backpressured_bytes),
        (1, 4, 6)
    );
    k.set_target("app", Target::from_ids(&["new"])).unwrap();
    let new = k.scope_snapshot("app").unwrap().providers["new"];
    assert_eq!(
        (
            new.load.running,
            new.load.pending(),
            new.peak_backpressured_bytes
        ),
        (0, 0, 0)
    );
    assert_eq!(k.service::<Port>("app").unwrap().call(|n, _| *n), Ok(2));
    for wait in &mut waits {
        assert_eq!(
            wait.as_mut().poll(&mut cx),
            Poll::Ready(Err(CallError::Retired))
        );
    }
    drop(held);
    let s = old.snapshot();
    assert_eq!(
        (
            s.load.running,
            s.load.pending(),
            s.load.queued_bytes,
            s.backpressured_bytes
        ),
        (0, 0, 0, 0)
    );
    assert_eq!((s.load.cancelled, s.load.rejected), (2, 0));
    assert_eq!(k.collect_retired(Duration::from_secs(5)).pending, 0);
}
