//! Reserve task ownership and pin generation resources before dispatch.

#[cfg(feature = "scheduling")]
use std::sync::{Arc, Weak};

use super::Generation;

use crate::resource::Resources;
use crate::task::{AsyncTask, TaskTicket};
use crate::{CallError, StartResult, TaskContext};

impl Generation {
    #[cfg(feature = "scheduling")]
    pub(crate) fn has_blocking_pool(&self) -> bool {
        self.task_pool.blocking.is_some()
    }

    #[cfg(feature = "scheduling")]
    pub(crate) fn has_async_queue(&self) -> bool {
        self.task_pool.has_async_queue()
    }

    #[cfg(feature = "scheduling")]
    pub(crate) fn spawn_blocking(
        &self,
        component: &'static str,
        name: &str,
        request: crate::scheduling::Request<'_>,
        task: crate::task::Task,
        tracking: crate::scheduling::Tracking,
    ) -> Result<Option<crate::TaskReceipt>, CallError> {
        self.enqueue_finite(
            component,
            name,
            request,
            crate::scheduling::FiniteTask::Blocking(task),
            tracking,
        )
    }

    #[cfg(feature = "scheduling")]
    pub(crate) fn enqueue_finite(
        &self,
        component: &'static str,
        name: &str,
        request: crate::scheduling::Request<'_>,
        task: crate::scheduling::FiniteTask,
        tracking: crate::scheduling::Tracking,
    ) -> Result<Option<crate::TaskReceipt>, CallError> {
        if matches!(task, crate::scheduling::FiniteTask::Async(_)) {
            self.task_pool.require_async_executor()?;
        }
        if request.signal.is_some_and(|signal| signal.cancelled()) {
            return Err(crate::ScheduleError::Cancelled.into());
        }
        let pool = self
            .task_pool
            .blocking
            .as_ref()
            .and_then(Weak::upgrade)
            .ok_or(crate::ScheduleError::Unsupported)?;
        let (mut ticket, pinned) = {
            let activity = self.gate.state.lock().expect("call gate");
            activity.check_open(component)?;
            let ticket = self
                .task_pool
                .record(&self.owners[component], name, false, true)?;
            let mut pins = self.job_pins.lock().expect("job pins");
            let cached = pins.entry(component).or_default();
            let pinned = cached.upgrade().unwrap_or_else(|| {
                let resources = self.resources.lock().expect("assembly resources");
                let pin = Arc::new(
                    resources
                        .as_ref()
                        .expect("open resources")
                        .pin(&self.plan, component),
                );
                *cached = Arc::downgrade(&pin);
                pin
            });
            (ticket, pinned)
        };
        // Inherited calls share the provider's resources and cancellation
        // boundary. Only fairness follows the calling scope across the handoff.
        ticket.flow_scope = request.scope.filter(|s| *s != self.scope).map(Arc::from);
        let options = request.options;
        let flow = crate::scheduling::Flow {
            scope: ticket
                .flow_scope
                .as_ref()
                .unwrap_or(&self.owners[component].scope)
                .clone(),
            source: component,
            group: options.group,
        };
        Ok(pool.submit(flow, options, ticket, pinned, task, tracking)?)
    }

    pub(crate) fn spawn_task(
        &self,
        component: &'static str,
        name: &str,
        critical: bool,
        task: impl for<'scope> FnOnce(TaskContext<'scope>) -> StartResult + Send + 'static,
    ) -> Result<(), CallError> {
        let (ticket, pinned) = self.reserve_task(component, name, critical)?;
        ticket.spawn(pinned, task)
    }

    pub(crate) fn spawn_async_task(
        &self,
        component: &'static str,
        name: &str,
        critical: bool,
        task: AsyncTask,
    ) -> Result<(), CallError> {
        self.task_pool.require_async_executor()?;
        let (ticket, pinned) = self.reserve_task(component, name, critical)?;
        ticket.dispatch_async(pinned, task);
        Ok(())
    }

    fn reserve_task(
        &self,
        component: &'static str,
        name: &str,
        critical: bool,
    ) -> Result<(TaskTicket, Resources), CallError> {
        let activity = self.gate.state.lock().expect("call gate");
        activity.check_open(component)?;
        let ticket = self
            .task_pool
            .add(&self.owners[component], name, critical)?;
        let resources = self.resources.lock().expect("assembly resources");
        let pinned = resources
            .as_ref()
            .expect("open resources")
            .pin(&self.plan, component);
        Ok((ticket, pinned))
    }
}
