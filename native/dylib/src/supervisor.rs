//! Publication belongs to the kernel. This module closes the private command
//! channel, joins the owning OS thread or the TLS-free local actor and issues one
//! permission to close. A late acknowledgement cannot undo quarantine.
use crate::{
    ImageStage, ImageTimeout, gate,
    image::{Handle, Image},
    owner::{Command, End, Root},
};
use std::{
    sync::{Arc, mpsc},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

pub(super) enum Sender {
    Dedicated(mpsc::SyncSender<Command>),
    #[cfg(feature = "shared-runtime")]
    Shared(tokio::sync::mpsc::Sender<Command>),
}
impl Sender {
    pub fn try_send(&self, cmd: Command) -> std::result::Result<(), mpsc::TrySendError<Command>> {
        match self {
            Self::Dedicated(tx) => tx.try_send(cmd),
            #[cfg(feature = "shared-runtime")]
            Self::Shared(tx) => tx.try_send(cmd).map_err(|e| match e {
                tokio::sync::mpsc::error::TrySendError::Full(v) => mpsc::TrySendError::Full(v),
                tokio::sync::mpsc::error::TrySendError::Closed(v) => {
                    mpsc::TrySendError::Disconnected(v)
                }
            }),
        }
    }
}

pub(super) enum Worker {
    Dedicated(JoinHandle<End>),
    #[cfg(feature = "shared-runtime")]
    Shared(crate::shared::Actor),
}
impl Worker {
    fn join(self) -> std::result::Result<End, &'static str> {
        match self {
            Self::Dedicated(thread) => thread.join().map_err(|_| "owner thread failed"),
            #[cfg(feature = "shared-runtime")]
            Self::Shared(actor) => actor.join(),
        }
    }
}

pub(super) struct Lane {
    pub tx: Sender,
    pub worker: Worker,
    pub root: Root,
    pub image: Arc<Image>,
}

// Its constructor is private to the supervisor. A permission owns both the
// specific handle and its image and can only be consumed once.
pub(super) struct ClosePermit(Handle, Arc<Image>);
impl ClosePermit {
    pub(super) fn into_parts(self) -> (Handle, Arc<Image>) {
        (self.0, self.1)
    }
}

pub(super) fn retire(
    lane: Lane,
    timeout: Duration,
) -> std::result::Result<bool, kernel::ComponentError> {
    let Lane {
        tx,
        worker,
        root,
        image,
    } = lane;
    // This is the only sender. Already accepted requests are drained first.
    drop(tx);
    let start = Instant::now();
    let remaining = || timeout.saturating_sub(start.elapsed());
    let (joined, result) = mpsc::sync_channel(1);
    let (release, permission) = mpsc::sync_channel::<ClosePermit>(1);
    let (done, closed) = mpsc::sync_channel(1);
    thread::Builder::new()
        .name("plugin-join".into())
        .spawn(move || {
            // is_finished() can be true before TLS destructors complete.
            let status = worker.join();
            if joined.send(status).is_ok()
                && let Ok(permit) = permission.recv()
            {
                let outcome = Handle::close(permit);
                let _ = done.send(outcome);
            }
        })?;
    let expired = |stage| ImageTimeout {
        stage,
        budget: timeout,
    };
    let joined = match result.recv_timeout(remaining()) {
        Ok(value) => value,
        Err(mpsc::RecvTimeoutError::Timeout) => return Err(expired(ImageStage::Join).into()),
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            return Err("join supervisor disconnected".into());
        }
    };
    let stopped = joined.as_ref().is_ok_and(|end| end.stopped.is_ok());
    let in_time = !remaining().is_zero();
    if !gate::permit(
        Arc::strong_count(&root.leases),
        joined.is_ok(),
        stopped,
        root.counts.empty(),
        in_time,
    ) {
        joined?.stopped?;
        if !in_time {
            return Err(expired(ImageStage::Join).into());
        }
        return Err("incomplete drain or outstanding code lease".into());
    }
    // Consume the owner, don't rely solely on a sampled count.
    Arc::try_unwrap(root.leases).map_err(|_| "outstanding code lease")?;
    match joined?.handle {
        None if !image.mapped(None)? => {
            if remaining().is_zero() {
                return Err(expired(ImageStage::Close).into());
            }
            Ok(false)
        }
        None => Err("failed dlopen left a mapping".into()),
        Some(handle) => {
            if remaining().is_zero() {
                return Err(expired(ImageStage::Close).into());
            }
            release
                .send(ClosePermit(handle, image))
                .map_err(|_| "close supervisor failed")?;
            // A queued acknowledgement can arrive after the deadline even
            // when recv_timeout succeeds. Never reverse quarantine on a tie.
            match closed.recv_timeout(remaining()) {
                Ok(Ok(())) if !remaining().is_zero() => Ok(true),
                Ok(Err(error)) => Err(error.into()),
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    Err("close supervisor disconnected".into())
                }
                _ => Err(expired(ImageStage::Close).into()),
            }
        }
    }
}
