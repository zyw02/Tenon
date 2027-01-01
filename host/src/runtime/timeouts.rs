//! The host owns ingress and collection. The loader owns each image's
//! startup, tool activation and physical retirement. No profile settings.
use dylib_loader::{DylibLoader, ImageTimeouts};
use plugin_sdk::{CallError, ComponentError, Result, ScheduleError, host::CallOptions};
use std::{
    error::Error,
    fmt,
    time::{Duration, Instant},
};

pub(super) fn loader() -> Result<DylibLoader> {
    let limits = ImageTimeouts {
        startup: Duration::from_secs(5),
        activation: Duration::from_secs(5),
        retirement: Duration::from_secs(5),
    };
    Ok(DylibLoader::new_with_timeouts(64 * 1024 * 1024, 4, limits)?
        .with_shared_runtime(1.try_into()?))
}

#[derive(Clone, Copy)]
pub(super) struct Timeouts {
    call: Duration,
    retirement: Duration,
}

impl Default for Timeouts {
    fn default() -> Self {
        Self {
            call: Duration::from_secs(5),
            retirement: Duration::from_secs(5),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeoutStage {
    /// The operation may already have had side effects. Do not replay.
    Call,
    /// Only the collector's wait ended. Consult the publication receipt.
    Retirement,
}

/// Expiration of a host budget. Earlier service deadlines, transport errors
/// and unknown outcomes keep their own types.
#[derive(Debug)]
pub struct HostTimeout {
    pub stage: TimeoutStage,
    pub budget: Duration,
    cause: Option<ComponentError>,
}

impl fmt::Display for HostTimeout {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let reason = match self.stage {
            TimeoutStage::Call => "host call deadline has elapsed, execution may have started",
            TimeoutStage::Retirement => "retirement wait deadline has elapsed, inspect status",
        };
        write!(f, "{reason} (budget {:?})", self.budget)
    }
}
impl Error for HostTimeout {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.cause.as_deref().map(|e| e as _)
    }
}

/// A secondary cleanup failure must not erase the original call failure.
#[derive(Debug)]
pub struct CallCleanupError {
    pub call: ComponentError,
    pub cleanup: ComponentError,
}
impl fmt::Display for CallCleanupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}, subsequent cleanup failed: {}",
            self.call, self.cleanup
        )
    }
}
impl Error for CallCleanupError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(self.call.as_ref())
    }
}

impl Timeouts {
    /// All host business entry points use a scheduled handle. Its clock
    /// already covers admission, queueing, execution and nested calls.
    pub(super) async fn call<T, F: Future<Output = Result<T>>>(
        self,
        work: impl FnOnce(CallOptions) -> F,
    ) -> Result<T> {
        let end = Instant::now() + self.call;
        let result = work(CallOptions::default().with_deadline(end)).await;
        self.finish_call(end, Instant::now(), result)
    }

    fn finish_call<T>(self, end: Instant, now: Instant, result: Result<T>) -> Result<T> {
        if now < end {
            return result;
        }
        // Never infer the outcome of a wire submission, or treat an error
        // string supplied by a plugin as evidence of a deadline.
        if let Err(error) = &result {
            let mut call = error.downcast_ref::<CallError>();
            while let Some(CallError::NamedService { error: inner, .. }) = call {
                call = Some(inner);
            }
            if !matches!(
                call,
                Some(CallError::Scheduling(ScheduleError::DeadlineExceeded))
            ) && error.downcast_ref::<ScheduleError>() != Some(&ScheduleError::DeadlineExceeded)
            {
                return result;
            }
        }
        Err(HostTimeout {
            stage: TimeoutStage::Call,
            budget: self.call,
            cause: result.err(),
        }
        .into())
    }

    /// A single bound spans every pass over the retired views. A future
    /// ready on the same poll as the timer must not acknowledge a late drain.
    pub(super) async fn collect<T>(
        self,
        work: impl Future<Output = Result<T>>,
    ) -> std::result::Result<Result<T>, HostTimeout> {
        let end = tokio::time::Instant::now() + self.retirement;
        let cause = match tokio::time::timeout_at(end, work).await {
            Ok(result) if result.is_err() || tokio::time::Instant::now() < end => {
                return Ok(result);
            }
            Ok(_) => None,
            Err(elapsed) => Some(elapsed.into()),
        };
        Err(HostTimeout {
            stage: TimeoutStage::Retirement,
            budget: self.retirement,
            cause,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Host;
    use plugin_sdk::{
        Manifest,
        channel::OutcomeUnknown,
        host::{self, PluginBatch, Target},
    };
    use std::{
        future::pending,
        task::{Context, Waker},
    };

    #[plugin_sdk::service(key = "test.host.budget", version = "1.0")]
    trait Clock {
        fn read(&self) -> Result<()>;
    }
    struct TestClock;
    impl Clock for TestClock {
        fn read(&self) -> Result<()> {
            Ok(())
        }
    }

    async fn clock_host() -> Result<Host> {
        let runtime = Host::start(None).await?;
        let mut batch = PluginBatch::new();
        host::register(
            &mut batch,
            Manifest::new("clock").provide::<ClockService>(0),
            |ctx| ctx.provide::<ClockService>(TestClock),
        )?;
        batch.install_async(&runtime.kernel).await?;
        runtime
            .kernel
            .set_target_async(runtime.scope(), Target::from_ids(&["clock"]))
            .await?;
        Ok(runtime)
    }

    #[test]
    fn a_tie_cannot_acknowledge_success_or_disguise_a_disconnect() {
        let limits = Timeouts::default();
        assert_eq!(limits.call, Duration::from_secs(5));
        assert_eq!(limits.retirement, Duration::from_secs(5));
        let end = Instant::now();
        let late = |r| limits.finish_call::<()>(end, end, r).unwrap_err();
        let early = limits
            .finish_call::<()>(
                end,
                end - Duration::from_nanos(1),
                Err(CallError::Scheduling(ScheduleError::DeadlineExceeded).into()),
            )
            .unwrap_err();
        assert!(early.is::<CallError>());
        let timeout = late(Ok(())).downcast::<HostTimeout>().unwrap();
        assert_eq!(timeout.stage, TimeoutStage::Call);
        assert_eq!(timeout.budget, limits.call);
        assert!(late(Err(OutcomeUnknown.into())).is::<OutcomeUnknown>());
        assert!(
            late(Err(
                std::io::Error::from(std::io::ErrorKind::BrokenPipe).into()
            ))
            .is::<std::io::Error>()
        );
        assert!(!late(Err("deadline_exceeded".into())).is::<HostTimeout>());
    }

    #[test]
    fn cleanup_evidence_cannot_change_a_call_or_replace_its_cause() -> Result<()> {
        use crate::{UpdateStage, runtime::Failures};
        for (collected, stage) in [
            (false, UpdateStage::NotApplicable),
            (true, UpdateStage::Completed),
        ] {
            let (value, receipt) = Failures::default().finish_call(Ok(42), collected)?;
            assert_eq!(value, 42);
            assert_eq!(receipt.retirement, stage);
            assert!(receipt.cleanup_error.is_none());
            let cause = Failures::default()
                .finish_call::<()>(Err(OutcomeUnknown.into()), collected)
                .unwrap_err();
            assert!(cause.is::<OutcomeUnknown>());
        }
        let pending = || {
            let mut failures = Failures::default();
            let timeout = HostTimeout {
                stage: TimeoutStage::Retirement,
                budget: Timeouts::default().retirement,
                cause: None,
            };
            failures.retirement(UpdateStage::Pending, timeout.into());
            failures
        };
        let (value, receipt) = pending().finish_call(Ok(42), true)?;
        assert_eq!(value, 42);
        assert_eq!(receipt.retirement, UpdateStage::Pending);
        assert_eq!(receipt.failed_revision, None);
        let timeout = receipt
            .cleanup_error
            .unwrap()
            .downcast::<HostTimeout>()
            .unwrap();
        assert_eq!(timeout.stage, TimeoutStage::Retirement);
        let mut collected = pending();
        collected.reclamation(Some(8), &"peer failure");
        collected.reclamation(Some(9), &"another failure");
        let (value, receipt) = collected.finish_call(Ok(17), true)?;
        assert_eq!(value, 17);
        assert_eq!(receipt.retirement, UpdateStage::Failed);
        assert_eq!(receipt.failed_revision, Some(8));
        assert!(receipt.cleanup_error.unwrap().is::<HostTimeout>());

        let combined = pending()
            .finish_call::<()>(Err(OutcomeUnknown.into()), true)
            .unwrap_err()
            .downcast::<CallCleanupError>()
            .unwrap();
        assert!(combined.source().unwrap().is::<OutcomeUnknown>());
        assert!(combined.cleanup.is::<HostTimeout>());
        Ok(())
    }

    #[tokio::test]
    async fn one_business_budget_reaches_the_handler_and_drains_on_timeout() -> Result<()> {
        let mut runtime = clock_host().await?;
        runtime.timeouts.call = Duration::from_millis(100);
        let service = runtime
            .kernel
            .service::<ClockService>(runtime.scope())
            .unwrap();
        ClockService::bind(&service).read()?;
        let (tx, rx) = tokio::sync::oneshot::channel();
        let port = &service;
        let begin = Instant::now();
        let mut request = Box::pin(runtime.timeouts.call(|options| async move {
            Ok(port
                .call_async_with(options, move |_, ctx| {
                    tx.send(ctx.deadline()).unwrap();
                    Box::pin(pending::<()>())
                })
                .await?)
        }));
        assert!(
            request
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        let at = rx.await?.expect("host deadline");
        assert!(at >= begin + runtime.timeouts.call);
        assert!(at <= Instant::now() + runtime.timeouts.call);
        assert_eq!(service.load()?.unwrap().running, 1);
        let error = tokio::time::timeout(Duration::from_secs(2), &mut request)
            .await?
            .unwrap_err();
        assert!(Instant::now() >= at);
        let timed = error.downcast_ref::<HostTimeout>().unwrap();
        assert_eq!(timed.stage, TimeoutStage::Call);
        assert_eq!(timed.budget, runtime.timeouts.call);
        assert!(timed.source().unwrap().is::<CallError>());
        assert_eq!(service.load()?.unwrap().running, 0);
        assert_eq!(
            runtime
                .kernel
                .scope_usage(runtime.scope())
                .unwrap()
                .in_flight_calls,
            0
        );
        runtime.shutdown().await
    }

    #[tokio::test]
    async fn completed_cleanup_failure_is_distinct_from_expiring_its_wait() {
        let limits = Timeouts::default();
        let result = limits
            .collect(async { Result::<()>::Err("deadline_exceeded".into()) })
            .await;
        let inner = result.unwrap().unwrap_err();
        assert!(!inner.is::<HostTimeout>());
        assert_eq!(inner.to_string(), "deadline_exceeded");
    }

    #[tokio::test]
    async fn retirement_timeout_preserves_publication_and_the_still_active_call() -> Result<()> {
        let mut runtime = clock_host().await?;
        runtime.timeouts.retirement = Duration::from_millis(20);
        let service = runtime
            .kernel
            .service::<ClockService>(runtime.scope())
            .unwrap();
        let mut running = Box::pin(service.call_async(|_, _| Box::pin(pending::<()>())));
        assert!(
            running
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        let error = tokio::time::timeout(Duration::from_secs(2), runtime.shutdown())
            .await?
            .unwrap_err();
        assert!(
            runtime
                .kernel
                .service::<ClockService>(runtime.scope())
                .is_none()
        );
        let timeout = error.downcast_ref::<HostTimeout>().unwrap();
        assert_eq!(timeout.stage, TimeoutStage::Retirement);
        assert_eq!(timeout.budget, runtime.timeouts.retirement);
        assert!(
            timeout
                .source()
                .unwrap()
                .is::<tokio::time::error::Elapsed>()
        );
        let scope = runtime.scope().to_owned();
        let usage = || runtime.kernel.scope_usage(&scope).unwrap();
        assert_eq!(usage().in_flight_calls, 1);
        assert_eq!(usage().retirements, 1);
        drop(running);
        runtime.timeouts = Timeouts::default();
        runtime.collect().await?;
        assert_eq!(usage().in_flight_calls, 0);
        assert_eq!(usage().retirements, 0);
        runtime.shutdown().await
    }
}
