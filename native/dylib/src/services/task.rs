//! Guest futures run under a real kernel scope. A blocking job can outlive
//! the service Future and must hold its own image pin through destruction.
use super::{Arc, Instance, Weak};
use plugin_abi::{
    Result, ServiceFuture, StartResult,
    task::{
        Blocking, BlockingJob, Group, Job, Load, Signal, TaskContext, TaskScopeStatus, TaskSignal,
    },
};
use std::time::{Duration, Instant};

struct SignalView(aios_kernel::TaskSignal);
impl Signal for SignalView {
    fn cancelled(&self) -> bool {
        self.0.is_cancelled()
    }
    fn deadline(&self) -> Option<Instant> {
        self.0.deadline()
    }
}
struct TaskView<'a>(aios_kernel::TaskContext<'a>);
impl Blocking for TaskView<'_> {
    fn cancelled(&self) -> bool {
        self.0.is_cancelled()
    }
    fn wait(&self, d: Duration) -> bool {
        self.0.wait(d)
    }
}
struct Pinned {
    callback: BlockingJob,
    owner: Arc<Instance>,
}
impl Pinned {
    fn invoke(self, c: aios_kernel::TaskContext<'_>) -> plugin_sdk::StartResult {
        let _flight = self.owner.enter_image(true)?;
        Ok((self.callback)(TaskContext(&TaskView(c)))?)
    }
}

pub(super) struct Host<T>(pub T, pub Weak<Instance>);
macro_rules! bridge {
    ($t:ty) => {
        impl Group for Host<$t> {
            fn child(&self) -> Result<Box<dyn Group + '_>> {
                Ok(Box::new(Host(self.0.child().map_err(err)?, self.1.clone())))
            }
            fn cancel(&self) {
                self.0.cancel()
            }
            fn load(&self) -> Load {
                let aios_kernel::Load {
                    ready_replicas,
                    draining_replicas,
                    running,
                    queued,
                    queued_bytes,
                    backpressured,
                    peak_backpressured,
                    waiting_for_quota,
                    concurrency_limit,
                    peak_running,
                    peak_queued,
                    peak_queued_bytes,
                    admitted,
                    rejected,
                    cancelled,
                    expired,
                } = self.0.load();
                Load {
                    ready_replicas,
                    draining_replicas,
                    running,
                    queued,
                    queued_bytes,
                    backpressured,
                    peak_backpressured,
                    waiting_for_quota,
                    concurrency_limit,
                    peak_running,
                    peak_queued,
                    peak_queued_bytes,
                    admitted,
                    rejected,
                    cancelled,
                    expired,
                }
            }
            fn status(&self) -> TaskScopeStatus {
                let aios_kernel::TaskScopeStatus {
                    closed,
                    cancelled,
                    outstanding,
                    peak_outstanding,
                } = self.0.status();
                TaskScopeStatus {
                    closed,
                    cancelled,
                    outstanding,
                    peak_outstanding,
                }
            }
            fn join(&self) -> ServiceFuture<'_, ()> {
                Box::pin(self.0.join())
            }
            fn run<'a>(&'a self, job: Job<'a>) -> ServiceFuture<'a, StartResult> {
                Box::pin(async move {
                    self.0
                        .run(|signal| job(TaskSignal(Arc::new(SignalView(signal)))))
                        .await
                        .map_err(err)
                })
            }
            fn wait(&self, due: Option<Instant>) -> ServiceFuture<'_, StartResult> {
                Box::pin(async move { self.0.wait_until(due).await.map_err(err) })
            }
            fn blocking(&self, name: &str, bytes: usize, callback: BlockingJob) -> StartResult {
                let owner = self.1.upgrade().ok_or("retired task owner")?;
                let pin = Pinned { callback, owner };
                self.0
                    .spawn_blocking(name, bytes, move |ctx| pin.invoke(ctx))
                    .map_err(err)
            }
        }
    };
}
fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}
bridge!(aios_kernel::TaskScope<'_>);
bridge!(aios_kernel::InvocationScope);
