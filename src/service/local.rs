//! Exclusive transfer of a dedicated, single-instance admission channel.
//! A live transfer pins exactly one assembly, like an in-flight service call.
use super::{Admission, Arc, CallError, ScheduleError, Service, ServiceHandle, ServicePool};
use crate::{Load, ServiceSchedule};
use std::{future::poll_fn, task::Poll};

#[must_use = "wait for the host to drain before returning a delegated channel"]
pub struct LocalChannel {
    pool: Arc<ServicePool>,
    admission: Admission,
    component: &'static str,
    returned: bool,
}

impl<S: Service> ServiceHandle<S> {
    /// Host-only transfer. Do not delegate shared budgets, inherited grants,
    /// named handlers, mixed providers or channels with pending operations.
    pub fn delegate_local(&self) -> Result<LocalChannel, CallError> {
        if self.grant.is_some() || self.key.name.is_some() {
            return Err(ScheduleError::PermissionDenied.into());
        }
        let (admission, binding) = self.admit()?;
        #[cfg(feature = "ctx")]
        if binding.branch.is_some() {
            return Err(ScheduleError::Unsupported.into());
        }
        if admission.shared_quota()
            || binding.owner.exports.len() != 1
            || !binding.owner.observes.is_empty()
            || binding.owner.observes_lifecycle
            || !binding.owner.imports.is_empty()
        {
            return Err(ScheduleError::Unsupported.into());
        }
        let pool = binding.pool().ok_or(ScheduleError::Unsupported)?.clone();
        pool.delegate()?;
        let lease = LocalChannel {
            pool,
            admission,
            component: binding.component(),
            returned: false,
        };
        if let Err(e) = lease.check() {
            lease.worker_exited();
            return Err(e);
        }
        Ok(lease)
    }
}

impl LocalChannel {
    pub fn schedule(&self) -> ServiceSchedule {
        self.pool.policy
    }
    pub fn revision(&self) -> u64 {
        self.admission.generation().revision()
    }
    pub fn scope(&self) -> &str {
        self.admission.generation().scope()
    }
    pub fn component(&self) -> &'static str {
        self.component
    }
    pub fn check(&self) -> Result<(), CallError> {
        self.admission
            .generation()
            .check_effect_registration(self.component)
    }

    /// Race this notification against worker completion. Register before
    /// checking so a replacement cannot be missed in the intervening gap.
    pub async fn revoked(&mut self) -> CallError {
        poll_fn(|cx| {
            self.pool.watch_local(Some(cx.waker().clone()));
            match self.check() {
                Ok(()) => Poll::Pending,
                Err(error) => Poll::Ready(error),
            }
        })
        .await
    }

    /// Only an authenticated final receipt, or positive confirmation of
    /// process exit, permits local reuse. A broken pipe alone does not.
    pub fn check_drain(&self, stats: &Load) -> Result<(), ScheduleError> {
        let (count, bytes) = self.schedule().queue_limits();
        if stats.running != 0
            || stats.queued != 0
            || stats.backpressured != 0
            || (stats.peak_backpressured != 0 && !self.schedule().waits_on_full())
            || stats.peak_backpressured as u64
                > stats
                    .admitted
                    .saturating_add(stats.cancelled)
                    .saturating_add(stats.expired)
            || stats.waiting_for_quota != 0
            || stats.concurrency_limit != 0
            || stats.queued_bytes != 0
            || stats.peak_running > self.schedule().initial_concurrency().get()
            || stats.peak_queued > count
            || stats.peak_queued_bytes > bytes
            || stats.peak_running as u64 > stats.admitted
            || (stats.peak_running == 0) != (stats.admitted == 0)
            || ((stats.peak_queued > 0 || stats.peak_backpressured > 0)
                && stats.peak_running != self.schedule().initial_concurrency().get())
            || stats.ready_replicas != 0
            || stats.draining_replicas != 0
        {
            return Err(ScheduleError::InvalidConfiguration);
        }
        Ok(())
    }

    pub fn drained(mut self, stats: Load) -> Result<(), ScheduleError> {
        self.check_drain(&stats)?;
        self.release(stats);
        Ok(())
    }

    /// Only the owning supervisor may attest that the worker has exited.
    pub fn worker_exited(mut self) {
        self.release(Load::default());
    }

    fn release(&mut self, stats: Load) {
        self.returned = true;
        self.pool.hand_back(stats);
    }
}

impl Drop for LocalChannel {
    fn drop(&mut self) {
        if !self.returned {
            // No implicit release on disconnect. A lost owner leaves the
            // old pool quarantined until the activation is retired.
            self.pool.watch_local(None);
        }
    }
}
