//! A top-level call can encounter a full scope or kernel after its service
//! slot is granted. Subscribe to the exhausted quota, return the slot before
//! suspending and retry admission only. Never retain a generation or a job.
use super::{CallError, ServicePool, WakeBatch};
use crate::{quota::Quota, runtime::State};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, Weak};
use std::task::Poll;

type Key = (usize, u64);

#[derive(Default)]
pub(super) struct Watches(BTreeMap<Key, Arc<Quota>>);

impl Watches {
    pub(super) fn recheck(&self, wakes: &mut WakeBatch) {
        for (&(_, id), quota) in &self.0 {
            if let Some(waker) = quota.unwatch(id) {
                wakes.push(waker);
            }
        }
    }

    pub(super) fn len(&self) -> usize {
        self.0.len()
    }
}

struct Subscription<'a> {
    pool: &'a ServicePool,
    quota: Arc<Quota>,
    key: Option<Key>,
    bytes: usize,
}

impl Drop for Subscription<'_> {
    fn drop(&mut self) {
        if let Some(key) = self.key {
            let mut wakes = WakeBatch::default();
            {
                let mut state = self.pool.state.lock().expect("service queue");
                state.shared.0.remove(&key);
                state.pressure.unsubscribe(self.bytes);
            }
            drop(self.quota.unwatch(key.1));
            // A cancelled or revoked caller must not consume the only
            // notification for an available shared slot.
            self.quota.notify_available(&mut wakes);
        }
    }
}

impl ServicePool {
    pub(crate) async fn wait_shared(
        &self,
        state: &Weak<Mutex<State>>,
        scope: &str,
        bytes: usize,
        error: CallError,
        check: impl Fn() -> Result<(), CallError>,
    ) -> Result<(), CallError> {
        if !self.policy.backpressure {
            return Err(error);
        }
        let Some(quota) = state
            .upgrade()
            .ok_or(CallError::Retired)?
            .lock()
            .expect("kernel state")
            .exhausted(scope, &error)
        else {
            return Err(error);
        };
        let mut watch = Subscription {
            pool: self,
            quota,
            key: None,
            bytes,
        };
        std::future::poll_fn(move |cx| {
            let waker = cx.waker().clone();
            // Release and registration synchronize on the quota's own lock.
            // Publication rechecks via the service lock. Do not take State
            // or clone/drop a foreign waker under either lock.
            let (ready, old) = {
                let mut state = self.state.lock().expect("service queue");
                if watch.key.is_none() && !state.quota_room(&self.policy, bytes) {
                    // Capacity may have opened since the failed admission.
                    // Retry without subscribing if we need no wait at all.
                    if watch.quota.in_use() < watch.quota.limit() {
                        drop(state);
                        return Poll::Ready(check());
                    }
                    return Poll::Ready(Err(state.reject_subscription().into()));
                }
                let (ticket, old) = watch.quota.watch(watch.key.map(|key| key.1), waker);
                if watch.key.is_none()
                    && let Some(id) = ticket
                {
                    let key = (Arc::as_ptr(&watch.quota).addr(), id);
                    state.shared.0.insert(key, watch.quota.clone());
                    state.pressure.subscribe(bytes);
                    watch.key = Some(key);
                }
                (ticket.is_none(), old)
            };
            drop(old);
            check()?;
            if ready {
                Poll::Ready(Ok(()))
            } else {
                Poll::Pending
            }
        })
        .await
    }
}
