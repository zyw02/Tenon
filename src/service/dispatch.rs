//! A typed extension to the same ordered, disposable listener records used by emit.
//! The SDK supplies the return semantics. The kernel owns all admission and cleanup.
use super::*;
use crate::TopicId;
use crate::inline_event::{Depth, ListenerEntry, Snapshot, Typed};
use crate::runtime::run_component;
use crate::scheduling::Permit;
use std::sync::atomic::Ordering;

// Publish only the explicitly supplied receiver. Sender labels, grants and
// interceptors never become listener authority. Filters see owner identity only.
#[derive(Clone)]
pub(crate) struct Receiver(Arc<dyn Any + Send + Sync>);
pub(super) struct Received(pub(super) Receiver);
pub(super) struct Filter(Box<dyn Fn(&crate::Context) -> bool + Send + Sync>);
pub(super) struct Global;
impl StartContext<'_> {
    pub fn global_listener(&mut self) -> StartContext<'_> {
        self.extend(Global)
    }
}
impl CallContext<'_> {
    pub fn with_receiver<T: Send + Sync + 'static>(&self, receiver: T) -> CallContext<'_> {
        self.extend(Receiver(Arc::new(receiver)))
    }
    pub fn receiver<T: 'static>(&self) -> Option<&T> {
        self.receiver_ref()?.downcast_ref()
    }
    /// A borrowed receiver for a resident SDK adapter. No owning pointer is exposed.
    #[doc(hidden)]
    pub fn receiver_ref(&self) -> Option<&(dyn Any + Send + Sync)> {
        Some(self.meta::<Received>()?.0.0.as_ref())
    }
    pub fn filter(
        &self,
        predicate: impl Fn(&crate::Context) -> bool + Send + Sync + 'static,
    ) -> CallContext<'_> {
        self.extend(Filter(Box::new(predicate)))
    }
    pub(crate) fn listeners<'g>(
        &self,
        topic: TopicId,
        generation: &'g Generation,
    ) -> Result<Snapshot<'g>, EmitError> {
        let entries = generation.listeners(topic);
        if let Some(filter) = self.meta::<Filter>() {
            return run_component(|| {
                let kept: Vec<_> = entries
                    .filter(|entry| {
                        entry.visibility.available()
                            && generation.provider_available(entry.component).is_ok()
                            && (entry.visibility.global
                                || (filter.0)(&generation.task_origin(entry.component).0.context))
                    })
                    .collect();
                Ok(Snapshot::Selected(kept.into_iter()))
            })
            .map_err(|reason| EmitError::Listener {
                component: self.component(),
                topic,
                reason,
            });
        }
        Ok(entries)
    }
}

/// Stack-only evidence of a currently executing continuation. Only the
/// kernel can construct it. It cannot outlive the reservation it describes.
#[doc(hidden)]
pub struct HookFrame<'a> {
    owner: &'a TaskOwner,
    request: Request<'a>,
    parent: Option<&'a HookFrame<'a>>,
    depth: usize,
}

fn borrow_slot<'a>(
    request: Request<'a>,
    source: &'static str,
    target: &TaskOwner,
    parent: Option<&'a HookFrame<'a>>,
) -> Result<Option<(ScopedLoan<'a>, usize)>, ScheduleError> {
    let mut current = parent;
    let mut active = (target.manifest.id == source).then_some(request);
    while let Some(frame) = current {
        if std::ptr::eq(frame.owner, target) {
            active = Some(frame.request);
            break;
        }
        current = frame.parent;
    }
    let Some(req) = active else {
        return Ok(None);
    };
    let Some(used) = req.inline else {
        return Ok(None);
    };
    // Only a nested continuation may reuse the slot. It cannot be shared
    // by two independent in-flight siblings or escape the outer call.
    if used.swap(true, Ordering::AcqRel) {
        return Err(ScheduleError::WouldDeadlock);
    }
    Ok(Some((ScopedLoan(used), req.slot)))
}
fn nested<'a>(
    request: Request<'a>,
    permit: Option<&'a Permit<'_>>,
    loan: &Option<(ScopedLoan<'_>, usize)>,
    inline: &'a crate::scheduling::DispatchSlot,
) -> Request<'a> {
    let mut next = request.enter(permit);
    if let Some((_, slot)) = loan {
        next.slot = *slot;
        next.inline = Some(inline);
    }
    next
}

impl From<ScheduleError> for EmitError {
    fn from(error: ScheduleError) -> Self {
        CallError::from(error).into()
    }
}

impl StartContext<'_> {
    #[doc(hidden)]
    pub fn on_dispatch<T: Topic>(
        &mut self,
        options: ListenerOptions,
        handler: impl Any + Send + Sync,
    ) -> Result<ListenerDisposer, MessageError> {
        self.on_dispatch_at::<T>(T::ID, options, handler)
    }

    #[doc(hidden)]
    pub fn on_dispatch_at<T: Topic>(
        &mut self,
        topic: TopicId,
        options: ListenerOptions,
        handler: impl Any + Send + Sync,
    ) -> Result<ListenerDisposer, MessageError> {
        self.events
            .allow_at::<T>(topic, &self.component.manifest.observes)?;
        let listener = Listener::typed(topic, self.labels.clone(), Box::new(handler), options);
        Ok(self.track_listener(listener))
    }
}

/// A snapshot entry borrows its dispatching call. The callback cannot be
/// detached from its permit, caller or original assembly generation.
/// Read the request from the emitter instead of copying it per listener.
#[doc(hidden)]
pub struct Delivery<'a, T: Topic> {
    generation: &'a Arc<Generation>,
    entry: &'a ListenerEntry,
    emitter: &'a CallContext<'a>,
    id: TopicId,
    topic: std::marker::PhantomData<fn() -> T>,
}
impl CallContext<'_> {
    #[doc(hidden)]
    pub fn dispatch<T: Topic>(
        &self,
    ) -> Result<impl Iterator<Item = Delivery<'_, T>> + use<'_, T>, EmitError> {
        self.dispatch_at::<T>(T::ID)
    }

    #[doc(hidden)]
    pub fn dispatch_at<T: Topic>(
        &self,
        topic: TopicId,
    ) -> Result<impl Iterator<Item = Delivery<'_, T>> + use<'_, T>, EmitError> {
        let ServiceAccess::Committed(generation) = self.access else {
            return Err(MessageError::Inactive(self.owner.id).into());
        };
        let source = self.owner.id;
        generation
            .events_for(source)
            .allow_at::<T>(topic, &self.owner.emits)?;
        generation.provider_available(source)?;
        Ok(self
            .listeners(topic, generation)?
            // A filter can itself dispose a registration. Recheck before
            // exposing it, and again on invocation of a saved callback.
            .filter(move |entry| {
                entry.visibility.available()
                    && generation.provider_available(entry.component).is_ok()
            })
            .map(move |entry| Delivery {
                generation,
                entry,
                emitter: self,
                id: topic,
                topic: std::marker::PhantomData,
            }))
    }
    fn admitted_events(&self) -> Result<ComponentEvents, MessageError> {
        let ServiceAccess::Committed(generation) = self.access else {
            return Err(MessageError::Inactive(self.owner.id));
        };
        Ok(generation.events_for(self.owner.id))
    }
    pub fn publish<T: Topic>(&self, payload: T::Payload) -> Result<u64, MessageError> {
        self.admitted_events()?.publish::<T>(payload)
    }
    pub fn subscribe<T: Topic>(&self) -> Result<crate::MessageSubscription<T>, MessageError> {
        self.admitted_events()?.subscribe::<T>()
    }
    #[doc(hidden)]
    pub fn publish_at<T: Topic>(
        &self,
        topic: TopicId,
        payload: T::Payload,
    ) -> Result<u64, MessageError> {
        self.admitted_events()?.publish_at::<T>(topic, payload)
    }
    #[doc(hidden)]
    pub fn subscribe_at<T: Topic>(
        &self,
        topic: TopicId,
    ) -> Result<crate::MessageSubscription<T>, MessageError> {
        self.admitted_events()?.subscribe_at::<T>(topic)
    }
}
impl<T: Topic> Delivery<'_, T> {
    pub fn component(&self) -> &'static str {
        self.entry.component
    }
    pub fn invoke_notification(&self, payload: &T::Payload) -> Result<(), EmitError> {
        let _depth = Depth::enter()?;
        self.check()?;
        crate::inline_event::deliver::<T>(
            payload,
            self.generation,
            self.id,
            std::iter::once(self.entry),
            // DSH contains errors per bound callback. Only broadcasts aggregate.
            false,
            Some(self.emitter),
        )
    }
    fn check(&self) -> Result<(), CallError> {
        if self.emitter.request.signal.is_some_and(|s| s.cancelled()) {
            return Err(ScheduleError::Cancelled.into());
        }
        self.generation.provider_available(self.emitter.owner.id)?;
        self.generation.provider_available(self.entry.component)
    }
    fn error(&self, reason: String) -> EmitError {
        EmitError::Listener {
            component: self.entry.component,
            topic: self.id,
            reason,
        }
    }
    fn target(&self) -> Option<Arc<Listener>> {
        let slot = self.entry.slot.upgrade()?;
        (slot.available()
            && self
                .generation
                .provider_available(self.entry.component)
                .is_ok())
        .then_some(slot)
    }
    fn context<'a>(
        &'a self,
        handler: &Typed,
        owner: &'a TaskOwner,
        request: Request<'a>,
    ) -> CallContext<'a> {
        CallContext {
            request,
            origin: &owner.context,
            owner: &owner.manifest,
            local: scoped::View::published(
                handler.labels.receiving(self.emitter.meta::<Receiver>()),
            ),
            bindings: &self.generation.bindings,
            invocation: None,
            access: ServiceAccess::Committed(self.generation),
        }
    }
    pub fn invoke<H: Any, R>(
        &self,
        deliver: impl for<'a> FnOnce(&'a H, CallContext<'a>) -> Result<R, ComponentError>,
    ) -> Result<Option<R>, EmitError> {
        self.invoke_in(None, |h, c, _| deliver(h, c))
    }

    pub fn invoke_in<H: Any, R>(
        &self,
        parent: Option<&HookFrame<'_>>,
        deliver: impl for<'a> FnOnce(
            &'a H,
            CallContext<'a>,
            &'a HookFrame<'a>,
        ) -> Result<R, ComponentError>,
    ) -> Result<Option<R>, EmitError> {
        let Some(slot) = self.target() else {
            return Ok(None);
        };
        let _depth = Depth::enter()?;
        let (owner, _) = self.generation.task_origin(self.entry.component);
        let pool = owner.services.as_deref();
        let (prior, from) = match parent {
            Some(frame) => (frame.request, &frame.owner.context),
            None => (
                self.emitter.request,
                &self.generation.task_origin(self.emitter.owner.id).0.context,
            ),
        };
        let caller = prior.caller(from);
        let mut request = prior.through(&caller);
        request.options = request.options.bounded(pool.and_then(|p| p.policy.timeout));
        if request.options.expired() {
            return Err(ScheduleError::DeadlineExceeded.into());
        }
        let loan = borrow_slot(self.emitter.request, self.emitter.owner.id, owner, parent)?;
        let permit = if loan.is_some() {
            None
        } else {
            pool.map(ServicePool::try_enter).transpose()?
        };
        self.check()?;
        let Some(item) = slot.claim_typed::<H>()? else {
            return Ok(None);
        };
        let inline =
            crate::scheduling::DispatchSlot::continuation(loan.as_ref().map(|(guard, _)| guard.0));
        let request = nested(request, permit.as_ref(), &loan, &inline);
        let frame = HookFrame {
            owner,
            request,
            parent,
            depth: parent.map_or(1, |f| f.depth + 1),
        };
        let ctx = self.context(&item, owner, request);
        let result = run_component(|| {
            deliver(
                item.handler.downcast_ref::<H>().expect("typed listener"),
                ctx,
                &frame,
            )
        });
        let released = run_component(|| {
            drop(item);
            Ok(())
        });
        released.map_err(|r| self.error(r))?;
        result.map(Some).map_err(|r| self.error(r))
    }

    pub async fn invoke_async<H: Any + Send + Sync, R>(
        &self,
        payload: &T::Payload,
        deliver: impl for<'a> FnOnce(
            &'a H,
            CallContext<'a>,
            &'a T::Payload,
        ) -> ServiceFuture<'a, Result<R, ComponentError>>,
    ) -> Result<Option<R>, EmitError> {
        self.invoke_with::<H, R, _>(payload, &mut (), None, |h, c, p, _, _| deliver(h, c, p))
            .await
    }

    /// The continuation is borrowed from the current chain and cannot outlive
    /// the enclosing reservation, even when the handler awaits its next step.
    pub async fn invoke_with<H: Any + Send + Sync, R, C>(
        &self,
        payload: &T::Payload,
        continuation: &mut C,
        parent: Option<&HookFrame<'_>>,
        deliver: impl for<'a> FnOnce(
            &'a H,
            CallContext<'a>,
            &'a T::Payload,
            &'a mut C,
            &'a HookFrame<'a>,
        ) -> ServiceFuture<'a, Result<R, ComponentError>>,
    ) -> Result<Option<R>, EmitError> {
        let Some(slot) = self.target() else {
            return Ok(None);
        };
        let (owner, _) = self.generation.task_origin(self.entry.component);
        let pool = owner.services.as_deref();
        let (prior, from) = match parent {
            Some(frame) => (frame.request, &frame.owner.context),
            None => (
                self.emitter.request,
                &self.generation.task_origin(self.emitter.owner.id).0.context,
            ),
        };
        let caller = prior.caller(from);
        let mut request = prior.through(&caller);
        request.options = request
            .options
            .bounded(pool.and_then(|p| p.policy.timeout))
            .at_least_bytes(T::retained_bytes(payload).max(std::mem::size_of_val(payload)));
        let wait = crate::scheduling::WaitCharge::default();
        let run = async {
            self.check()?;
            let depth = parent.map_or(1, |f| f.depth + 1);
            if depth > crate::inline_event::MAX_EMIT_DEPTH {
                return Err(EmitError::DepthLimit(crate::inline_event::MAX_EMIT_DEPTH));
            }
            let loan = borrow_slot(self.emitter.request, self.emitter.owner.id, owner, parent)?;
            let permit: Option<Permit<'_>> = match pool {
                _ if loan.is_some() => None,
                None => None,
                Some(p) if request.holds(&owner.context) => Some(p.try_enter().map_err(|e| {
                    if e == ScheduleError::Busy {
                        ScheduleError::WouldDeadlock
                    } else {
                        e
                    }
                })?),
                // An inline re-entry cannot wait for its own caller to return.
                Some(p)
                    if self.emitter.owner.id == self.entry.component
                        || p.policy.replication == crate::Replication::Keyed =>
                {
                    Some(p.try_enter()?)
                }
                Some(p) => Some(
                    p.enter(
                        ChannelScope {
                            name: request.scope.unwrap_or(self.generation.scope()),
                            grant: None,
                        },
                        self.emitter.owner.id,
                        request.options,
                        request.callers,
                        &wait,
                        || self.check(),
                    )
                    .await?,
                ),
            };
            self.check()?;
            if request.options.expired() {
                return Err(ScheduleError::DeadlineExceeded.into());
            }
            let Some(item) = slot.claim_typed::<H>()? else {
                return Ok(None);
            };
            let inline = crate::scheduling::DispatchSlot::continuation(
                loan.as_ref().map(|(guard, _)| guard.0),
            );
            let request = nested(request, permit.as_ref(), &loan, &inline);
            let frame = HookFrame {
                owner,
                request,
                parent,
                depth,
            };
            let ctx = self.context(&item, owner, request);
            let mut job = run_component(|| {
                Ok(deliver(
                    item.handler.downcast_ref::<H>().expect("typed listener"),
                    ctx,
                    payload,
                    continuation,
                    &frame,
                ))
            })
            .map_err(|r| self.error(r))?;
            let guarded =
                std::future::poll_fn(|cx| match run_component(|| Ok(job.as_mut().poll(cx))) {
                    Ok(poll) => poll.map(|result| run_component(|| result)),
                    Err(reason) => std::task::Poll::Ready(Err(reason)),
                });
            // A nested continuation borrows its caller's slot. Only the
            // outer permit reports a sample, including time spent suspended.
            let result = Permit::run(permit.as_ref(), None, guarded).await;
            let dropped = run_component(|| {
                drop(job);
                Ok(())
            });
            let released = run_component(|| {
                drop(item);
                Ok(())
            });
            dropped.map_err(|r| self.error(r))?;
            released.map_err(|r| self.error(r))?;
            result.map(Some).map_err(|r| self.error(r))
        };
        owner
            .clock
            .until_service(
                request.options.deadline,
                pool.map(|p| (p, &wait)),
                std::pin::pin!(run),
            )
            .await
    }
}
