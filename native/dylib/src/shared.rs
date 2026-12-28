//! A bounded number of local executors. Only the launch descriptor crosses
//! threads. The factory, !Send object and borrowed futures stay on one lane.
use crate::{
    Result,
    image::Image,
    owner::{self, Command, End, Root, Status},
};
use std::{
    num::NonZeroUsize,
    sync::{Arc, Mutex, Weak, mpsc},
    thread,
};
use tokio::{
    runtime::Builder,
    sync::mpsc as mailbox,
    task::{self, LocalSet},
};

pub(super) struct Pool {
    width: NonZeroUsize,
    lanes: Mutex<Vec<Weak<Thread>>>,
}

struct Thread {
    // Close the control inbox before joining the worker.
    launch: Option<mailbox::UnboundedSender<Launch>>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Drop for Thread {
    fn drop(&mut self) {
        drop(self.launch.take());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

struct Launch {
    image: Arc<Image>,
    root: Root,
    config: String,
    inbox: mailbox::Receiver<Command>,
    ready: Status,
    joined: mpsc::SyncSender<End>,
}

impl Thread {
    fn create(index: usize) -> Result<Arc<Self>> {
        // Only admission-approved image launches enter this control channel.
        // It never receives plugin calls. Each live generation owns one slot.
        let (launch, mut launches) = mailbox::unbounded_channel::<Launch>();
        let runtime = Builder::new_current_thread()
            .enable_time()
            .build()
            .map_err(|e| e.to_string())?;
        let worker = thread::Builder::new()
            .name(format!("plugin-dylib-{index}"))
            .spawn(move || {
                let local = LocalSet::new();
                local.block_on(&runtime, async move {
                    while let Some(next) = launches.recv().await {
                        // SAFETY: Pool::start is reachable only after approval
                        // and the shared-specific preflight of this sealed image.
                        let actor = task::spawn_local(unsafe {
                            owner::execute_shared(
                                next.image,
                                next.root,
                                next.config,
                                next.inbox,
                                next.ready,
                            )
                        });
                        task::spawn_local(async move {
                            // A failed task never hands out an End. Drop any
                            // panic payload here, while the image stays pinned.
                            if let Ok(end) = actor.await {
                                let _ = next.joined.send(end);
                            }
                        });
                    }
                });
            })
            .map_err(|e| e.to_string())?;
        Ok(Arc::new(Self {
            launch: Some(launch),
            worker: Some(worker),
        }))
    }
}

pub(super) struct Actor {
    _thread: Arc<Thread>,
    joined: mpsc::Receiver<End>,
}

impl Actor {
    pub fn join(self) -> std::result::Result<End, &'static str> {
        self.joined
            .recv()
            .map_err(|_| "shared plugin did not exit cleanly")
    }
}

impl Pool {
    pub fn new(width: NonZeroUsize) -> Self {
        Self {
            width,
            lanes: Mutex::default(),
        }
    }

    fn acquire(&self) -> Result<Arc<Thread>> {
        let mut lanes = self.lanes.lock().unwrap();
        // Weak entries avoid keeping idle runtimes resident. Every actor has
        // one strong reference. Choose the least populated live lane.
        if let Some(slot) = lanes.iter().position(|lane| lane.strong_count() == 0) {
            let lane = Thread::create(slot)?;
            lanes[slot] = Arc::downgrade(&lane);
            return Ok(lane);
        }
        if lanes.len() < self.width.get() {
            let lane = Thread::create(lanes.len())?;
            lanes.push(Arc::downgrade(&lane));
            return Ok(lane);
        }
        let (slot, weakest) = lanes
            .iter()
            .enumerate()
            .min_by_key(|(_, l)| l.strong_count())
            .unwrap();
        if let Some(lane) = weakest.upgrade() {
            return Ok(lane);
        }
        let lane = Thread::create(slot)?;
        lanes[slot] = Arc::downgrade(&lane);
        Ok(lane)
    }

    /// # Safety
    /// Only launch a sealed image carrying explicit shared approval, after
    /// checking the additional image restrictions in preflight.
    pub unsafe fn start(
        &self,
        image: Arc<Image>,
        root: Root,
        config: String,
        ready: Status,
    ) -> Result<(mailbox::Sender<Command>, Actor)> {
        let lane = self.acquire()?;
        let (tx, inbox) = mailbox::channel(1);
        let (joined, result) = mpsc::sync_channel(1);
        let request = Launch {
            image,
            root,
            config,
            inbox,
            ready,
            joined,
        };
        lane.launch
            .as_ref()
            .expect("live worker")
            .send(request)
            .map_err(|_| "shared runtime unavailable")?;
        Ok((
            tx,
            Actor {
                _thread: lane,
                joined: result,
            },
        ))
    }
}
