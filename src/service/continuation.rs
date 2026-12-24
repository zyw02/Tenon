//! Host-only around-handler continuations. The wrapper holds normal
//! admission; a verified nested edge may borrow that slot exclusively.
use super::*;

#[doc(hidden)]
pub struct AsyncServiceContinuation<'a> {
    active: &'a CallContext<'a>,
    consumer: &'a crate::Context,
    bindings: &'a Bindings,
    source: &'a Request<'a>,
    parent: Option<&'a Self>,
}

#[doc(hidden)]
pub trait WrappedServiceOperation<S: Service, R>: Send {
    fn invoke<'a>(
        self,
        api: &'a S::Api,
        frame: &'a AsyncServiceContinuation<'a>,
    ) -> ServiceFuture<'a, R>
    where
        Self: 'a;
}

struct Wrapper<'a, S, Op> {
    edge: &'a DependencyMember<'a, S>,
    parent: Option<&'a AsyncServiceContinuation<'a>>,
    run: Op,
}

impl<S: Service, R, Op: WrappedServiceOperation<S, R>> ServiceOperation<S, R>
    for Wrapper<'_, S, Op>
{
    fn invoke<'a>(self, api: &'a S::Api, ctx: CallContext<'a>) -> ServiceFuture<'a, R>
    where
        Self: 'a,
    {
        Box::pin(async move {
            let frame = self.edge.frame(&ctx, self.parent);
            self.run.invoke(api, &frame).await
        })
    }
}

impl<S: Service> DependencyMember<'_, S> {
    pub(super) fn frame<'a>(
        &'a self,
        active: &'a CallContext<'a>,
        parent: Option<&'a AsyncServiceContinuation<'a>>,
    ) -> AsyncServiceContinuation<'a> {
        AsyncServiceContinuation {
            active,
            consumer: self.consumer,
            bindings: self.bindings,
            source: &self.request,
            parent,
        }
    }

    pub(super) fn borrow_frame<'a>(
        &'a self,
        binding: &Binding,
        first: &'a AsyncServiceContinuation<'a>,
    ) -> Result<Option<(Request<'a>, ScopedLoan<'a>)>, CallError> {
        let mut cursor = Some(first);
        while let Some(frame) = cursor {
            cursor = frame.parent;
            if !crate::rules::continuation_allowed(
                frame.active.origin.same_instance(&binding.instance.context),
                frame.consumer.same_instance(self.consumer),
                std::ptr::eq(frame.bindings, self.bindings),
                frame.source.same_dispatch(self.request),
            ) {
                continue;
            }
            let request = frame.active.request;
            let Some(flag) = request.inline else { break };
            if flag.swap(true, std::sync::atomic::Ordering::AcqRel) {
                return Err(ScheduleError::WouldDeadlock.into());
            }
            return Ok(Some((request, ScopedLoan(flag))));
        }
        Ok(None)
    }

    /// Only the driver receives this borrowed frame. Dropping a suspended
    /// future releases the loan before its outer permit is returned.
    #[doc(hidden)]
    pub async fn call_wrapped_operation<R>(
        &self,
        parent: Option<&AsyncServiceContinuation<'_>>,
        run: impl WrappedServiceOperation<S, R>,
    ) -> Result<R, CallError> {
        self.call_operation(Wrapper {
            edge: self,
            parent,
            run,
        })
        .await
    }

    #[doc(hidden)]
    pub async fn call_continued_operation<R>(
        &self,
        parent: Option<&AsyncServiceContinuation<'_>>,
        run: impl ServiceOperation<S, R>,
    ) -> Result<R, CallError> {
        if let Some(first) = parent {
            let binding = self.binding()?;
            if let Some((request, _loan)) = self.borrow_frame(&binding, first)? {
                if request.signal.is_some_and(|s| s.cancelled()) {
                    return Err(ScheduleError::Cancelled.into());
                }
                let (api, ctx) = binding.invocation::<S>(
                    self.bindings,
                    self.access,
                    self.target,
                    Some((self.consumer, self.requested())),
                    #[cfg(feature = "ctx")]
                    Some(&self.layers),
                    request,
                )?;
                return binding
                    .instance
                    .clock
                    .until(
                        request.options.deadline,
                        std::pin::pin!(async { Ok(run.invoke(api.as_ref(), ctx).await) }),
                    )
                    .await;
            }
        }
        self.call_operation(run).await
    }
}

impl CallContext<'_> {
    #[doc(hidden)]
    pub async fn with_continued_operation<S: Service, R>(
        &self,
        parent: Option<&AsyncServiceContinuation<'_>>,
        run: impl ServiceOperation<S, R>,
    ) -> Result<R, CallError> {
        self.dependency::<S>(ServiceKey::unnamed(S::ID))?
            .call_continued_operation(parent, run)
            .await
    }
}
