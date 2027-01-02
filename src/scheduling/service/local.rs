//! A dedicated channel may move to its trusted execution host. There is
//! never a second independently spendable pool. The normal path remains
//! closed until the host confirms drain or the supervisor confirms exit.
use super::{Load, Replication, ScheduleError, ServicePool, Waker};

#[derive(Default)]
pub(super) struct Owner {
    pub(super) waker: Option<Waker>,
}

impl ServicePool {
    pub(crate) fn delegate(&self) -> Result<(), ScheduleError> {
        let mut state = self.state.lock().expect("service queue");
        // Existing worker grants carry no independent sender limits.
        if self.policy.replication != Replication::Singleton
            || state.resize.is_some()
            || (self.policy.waits_on_full() && self.policy.sender_limits() != (None, None))
        {
            return Err(ScheduleError::Unsupported);
        }
        #[cfg(feature = "joint-scheduling")]
        if state.joint.is_some() {
            return Err(ScheduleError::Unsupported);
        }
        self.centralize(&mut state);
        if state.shared.len() != 0
            || !crate::rules::can_delegate(
                state.delegated(),
                state.load.running,
                state.load.pending(),
            )
        {
            return Err(ScheduleError::Busy);
        }
        state.local = Some(Box::default());
        Ok(())
    }

    pub(crate) fn watch_local(&self, next: Option<Waker>) {
        let old = {
            let mut state = self.state.lock().expect("service queue");
            let owner = state.local.as_mut().expect("live local owner");
            std::mem::replace(&mut owner.waker, next)
        };
        drop(old);
    }

    pub(crate) fn hand_back(&self, final_load: Load) {
        let owner = {
            let mut state = self.state.lock().expect("service queue");
            let load = &mut state.load;
            load.peak_running = load.peak_running.max(final_load.peak_running);
            load.peak_queued = load.peak_queued.max(final_load.peak_queued);
            load.peak_backpressured = load.peak_backpressured.max(final_load.peak_backpressured);
            load.peak_queued_bytes = load.peak_queued_bytes.max(final_load.peak_queued_bytes);
            load.admitted = load.admitted.saturating_add(final_load.admitted);
            load.rejected = load.rejected.saturating_add(final_load.rejected);
            load.cancelled = load.cancelled.saturating_add(final_load.cancelled);
            load.expired = load.expired.saturating_add(final_load.expired);
            let owner = state.local.take().expect("unique local owner");
            self.ready.reopen(&state);
            owner
        };
        drop(owner);
    }
}
