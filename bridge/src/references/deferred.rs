use super::{Result, Wire};
use serde_json::Value;
use std::{io, sync::Arc, time::Duration};
use tokio::{
    runtime::Handle,
    sync::{OwnedSemaphorePermit, Semaphore, watch},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

pub(super) struct Budget {
    tasks: Arc<Semaphore>,
    bytes: Arc<Semaphore>,
}

impl Budget {
    pub(super) fn new(wire: &Wire, capacity: usize) -> Self {
        Self {
            tasks: Arc::new(Semaphore::new(capacity.min(wire.limits.pending))),
            bytes: Arc::new(Semaphore::new(wire.limits.buffered_bytes)),
        }
    }
}

enum Settlement {
    Result(std::result::Result<Value, String>, OwnedSemaphorePermit),
    Refused(&'static str),
}

struct Measure(usize);
impl io::Write for Measure {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 = self
            .0
            .checked_sub(bytes.len())
            .ok_or(io::ErrorKind::FileTooLarge)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Settlement {
    fn cached(value: Result<Value>, max: usize, budget: Arc<Semaphore>) -> Self {
        let value = value.map_err(|error| error.to_string());
        let mut bytes = Measure(max);
        if serde_json::to_writer(&mut bytes, &value).is_err() {
            return Self::Refused("deferred result exceeds frame limit");
        }
        match budget.try_acquire_many_owned((max - bytes.0) as u32) {
            Ok(permit) => Self::Result(value, permit),
            Err(_) => Self::Refused("deferred result capacity exhausted"),
        }
    }

    fn resolve(&self) -> Result<Value> {
        match self {
            Self::Result(value, _charge) => value.clone().map_err(Into::into),
            Self::Refused(reason) => Err((*reason).into()),
        }
    }
}

type Watch = watch::Receiver<Option<Arc<Settlement>>>;

pub(super) struct Deferred {
    cancelled: CancellationToken,
    result: Watch,
}

impl Deferred {
    pub(super) fn reserve(
        wire: &Wire,
        budget: &Budget,
        timeout: Duration,
    ) -> Result<(Self, Producer)> {
        let permit = budget
            .tasks
            .clone()
            .try_acquire_owned()
            .map_err(|_| "deferred work capacity exhausted")?;
        let (send, result) = watch::channel(None);
        let cancelled = wire.stop.child_token();
        let producer = Producer {
            permit,
            budget: budget.bytes.clone(),
            send,
            cancelled: cancelled.clone(),
            finish: wire.finish.clone(),
            max: wire.limits.max_frame,
            expires: Instant::now()
                .checked_add(timeout)
                .ok_or("invalid deferred reference deadline")?,
        };
        Ok((Self { cancelled, result }, producer))
    }

    pub(super) fn waiter(&self) -> Waiter {
        Waiter {
            result: self.result.clone(),
            cancelled: self.cancelled.clone(),
        }
    }
}

pub(super) struct Producer {
    permit: OwnedSemaphorePermit,
    budget: Arc<Semaphore>,
    send: watch::Sender<Option<Arc<Settlement>>>,
    cancelled: CancellationToken,
    finish: CancellationToken,
    max: usize,
    expires: Instant,
}

impl Producer {
    pub(super) fn spawn(
        self,
        runtime: Handle,
        work: impl Future<Output = Result<Value>> + Send + 'static,
    ) {
        runtime.spawn(async move {
            let _running = self.permit;
            let result = tokio::select! { biased;
                _ = self.cancelled.cancelled() => return,
                _ = self.finish.cancelled() => return,
                _ = tokio::time::sleep_until(self.expires) => Settlement::Refused("deferred reference timed out"),
                result = work => Settlement::cached(result, self.max, self.budget),
            };
            self.send.send_replace(Some(Arc::new(result)));
        });
    }
}

impl Drop for Deferred {
    fn drop(&mut self) {
        self.cancelled.cancel();
    }
}

pub(super) struct Waiter {
    result: Watch,
    cancelled: CancellationToken,
}

impl Waiter {
    pub(super) async fn wait(mut self) -> Result<Value> {
        tokio::select! { biased;
            _ = self.cancelled.cancelled() => Err("deferred reference revoked".into()),
            result = self.result.wait_for(Option::is_some) => result
                .map_err(|_| "deferred reference ended without a result")?
                .as_ref().expect("only a settled value is returned").resolve(),
        }
    }
}
