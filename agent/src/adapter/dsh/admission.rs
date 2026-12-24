//! The DSH implementation stays in Node. A normal kernel service call covers
//! the interval from permission to run until the trusted adapter reports that
//! the underlying operation has actually stopped. No tool arguments or session
//! identifiers are needed for this protocol.
use std::future::{Future, pending, poll_fn};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::Poll;

use crate::{Result, channel_policy::SingleInstanceChannel};
use aios_kernel::{
    CallError, CallOptions, KernelBuilder, Manifest, Service, ServiceHandle, ServiceId,
};

/// One scheduling identity per mounted provider. Multiple operations of one
/// provider resolve to the same identity instead of allocating per-tool pools.
pub struct NativeExecution;
impl Service for NativeExecution {
    const ID: ServiceId = ServiceId {
        name: "adapter.native.execution",
        major: 1,
    };
    type Api = ();
}

/// Declare the control endpoint of a provider whose handler stays in DSH.
pub fn register(
    builder: &mut KernelBuilder,
    component: &'static str,
    rule: SingleInstanceChannel,
) -> Result<()> {
    builder.register(
        Manifest::new(component)
            .provides_named::<NativeExecution>(component, 0)
            .scheduled(rule.schedule()),
        move |ctx| ctx.publish_named::<NativeExecution>(component, Box::new(())),
    )?;
    Ok(())
}

/// Owned by the host connection, never by a client awaiting its reply. Release
/// only after native completion or confirmed termination of the worker.
/// Aborting an *ungranted* acquisition just drops the queued kernel call.
#[must_use = "keep the guard until native execution has actually finished"]
pub struct InFlight {
    _call: Pin<Box<dyn Future<Output = std::result::Result<(), CallError>> + Send>>,
}

/// Reserve using the same service pool as ordinary Rust invocations. A pending
/// service call retains its binding, admission and permit. After the initial
/// grant the host holds it without polling, so a later deadline cannot recycle
/// a slot while Node is still executing. The worker handles cancellation.
pub async fn acquire(
    handle: Arc<ServiceHandle<NativeExecution>>,
    options: CallOptions,
) -> std::result::Result<InFlight, CallError> {
    let entered = Arc::new(AtomicBool::new(false));
    let mark = entered.clone();
    let mut call = Box::pin(async move {
        handle
            .call_async_with(options, move |_, _| {
                mark.store(true, Ordering::Release);
                Box::pin(pending::<()>())
            })
            .await
    });
    poll_fn(|cx| match call.as_mut().poll(cx) {
        Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
        Poll::Ready(Ok(())) => unreachable!("pending until released by the adapter"),
        Poll::Pending if entered.load(Ordering::Acquire) => Poll::Ready(Ok(())),
        Poll::Pending => Poll::Pending,
    })
    .await?;
    Ok(InFlight { _call: call })
}
