//! Replica objects belong to their service binding. The scheduler holds no
//! plugin function pointer, even when a retired handle has a pending waiter.
use std::any::Any;
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex};

use super::ServiceHandle;
use crate::runtime::run_component;
use crate::{CallError, ComponentError, ScheduleError, Service};

type Handler = Arc<dyn Any + Send + Sync>;
type Factory = dyn Fn(usize) -> Result<Handler, ComponentError> + Send + Sync;

pub(super) struct Table {
    factory: Box<Factory>,
    active: Mutex<Vec<Handler>>,
}

impl Table {
    pub(super) fn new<S: Service>(
        count: usize,
        factory: impl Fn(usize) -> Result<Box<S::Api>, ComponentError> + Send + Sync + 'static,
    ) -> Result<Self, ComponentError> {
        let make = move |i| Ok(Arc::new(factory(i)?) as Handler);
        let handlers = (0..count)
            .map(&make)
            .collect::<Result<Vec<_>, ComponentError>>()?;
        Ok(Self {
            factory: Box::new(make),
            active: Mutex::new(handlers),
        })
    }

    pub(super) fn get<S: Service>(&self, index: usize) -> Option<Arc<Box<S::Api>>> {
        let handler = self
            .active
            .lock()
            .expect("handler table")
            .get(index)?
            .clone();
        handler.downcast().ok()
    }
}

impl<S: Service> ServiceHandle<S> {
    /// Host only. Change the number of handlers across all exports of a
    /// local provider. A slot with live route owners cannot be removed.
    /// A cancelled shrink restores the previous routing. A failed expansion
    /// drops uncommitted handlers without changing live service bindings.
    pub async fn resize_replicas(&self, count: NonZeroUsize) -> Result<(), CallError> {
        if self.grant.is_some() {
            return Err(ScheduleError::PermissionDenied.into());
        }
        let (admission, provider) = self.admit()?;
        let view = &admission.generation().bindings;
        let pool = provider.pool().ok_or(ScheduleError::Unsupported)?;
        let count = count.get();
        let resize = pool.resize(count)?;
        if count == resize.old {
            return Ok(());
        }

        let bindings: Vec<_> = view
            .services
            .values()
            .filter_map(|b| b.upgrade())
            .filter(|b| Arc::ptr_eq(&b.instance, &provider.instance))
            .collect();
        let mut staged = Vec::with_capacity(bindings.len());
        // No scheduler or registry lock while calling the provider's factory.
        for binding in &bindings {
            let table = binding
                .service
                .downcast_ref::<Table>()
                .ok_or(ScheduleError::Unsupported)?;
            let mut extra = Vec::new();
            for slot in resize.old..count {
                extra.push(
                    run_component(|| (table.factory)(slot))
                        .map_err(|_| ScheduleError::FactoryFailed)?,
                );
            }
            staged.push((table, extra));
        }
        resize.drain(|| self.recheck()).await?;
        {
            let state = self.state.upgrade().ok_or(CallError::Retired)?;
            let state = state.lock().expect("kernel state");
            state.recheck(&self.scope, self.key, &self.expected, self.grant.as_ref())?;
            // Only lower slots can be selected during a shrink. The new
            // upper slots are invisible until all aliases have been installed.
            for (table, extra) in &mut staged {
                let mut handlers = table.active.lock().expect("handler table");
                if count < resize.old {
                    *extra = handlers.split_off(count);
                } else {
                    handlers.append(extra);
                }
            }
            resize.publish();
        }
        // User destructors and waiter wakeups stay outside all internal locks.
        drop(staged);
        drop(resize);
        Ok(())
    }
}
