use std::any::Any;
use std::cell::Cell;
use std::error::Error;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

use crate::runtime::{Admission, Generation, run_component};
use crate::{CallError, MessageError, StartResult, Topic, TopicId};

pub(crate) const MAX_EMIT_DEPTH: usize = 64;
thread_local! {
    static EMIT_DEPTH: Cell<usize> = const { Cell::new(0) };
}

pub(crate) struct Depth;

impl Depth {
    pub(crate) fn enter() -> Result<Self, EmitError> {
        EMIT_DEPTH.with(|depth| {
            if depth.get() == MAX_EMIT_DEPTH {
                return Err(EmitError::DepthLimit(MAX_EMIT_DEPTH));
            }
            depth.set(depth.get() + 1);
            Ok(Self)
        })
    }
}

impl Drop for Depth {
    fn drop(&mut self) {
        EMIT_DEPTH.with(|depth| depth.set(depth.get() - 1));
    }
}

/// A synchronous event could not enter or complete dispatch.
#[derive(Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum EmitError {
    Access(MessageError),
    Admission(CallError),
    DepthLimit(usize),
    /// One or more synchronous listeners failed, in dispatch order.
    Aggregate(Vec<EmitError>),
    Listener {
        component: &'static str,
        topic: TopicId,
        reason: String,
    },
}

impl From<MessageError> for EmitError {
    fn from(error: MessageError) -> Self {
        Self::Access(error)
    }
}

impl From<CallError> for EmitError {
    fn from(error: CallError) -> Self {
        Self::Admission(error)
    }
}

impl fmt::Display for EmitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Access(error) => error.fmt(f),
            Self::Admission(error) => error.fmt(f),
            Self::Aggregate(errors) => write!(f, "{} synchronous listener(s) failed", errors.len()),
            Self::DepthLimit(limit) => write!(f, "nested event dispatch limit ({limit}) reached"),
            Self::Listener {
                component,
                topic,
                reason,
            } => {
                write!(f, "listener in {component} failed for {topic}: {reason}")
            }
        }
    }
}

impl Error for EmitError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Access(error) => Some(error),
            Self::Admission(error) => Some(error),
            _ => None,
        }
    }
}

#[cfg(feature = "ctx")]
pub(crate) struct Inline<'a> {
    #[cfg(feature = "scheduling")]
    pub(crate) receiver: Option<crate::service::dispatch::Receiver>,
    pub(crate) generation: &'a Arc<Generation>,
    #[cfg(feature = "scheduling")]
    pub(crate) request: crate::scheduling::Request<'a>,
}
#[cfg(not(feature = "ctx"))]
type Inline<'a> = &'a Arc<Generation>;
type Callback = dyn Fn(Inline<'_>, &dyn Any) -> StartResult + Send + Sync;

#[cfg(all(feature = "ctx", feature = "scheduling"))]
pub(crate) struct Typed {
    pub(crate) labels: crate::service::scoped::Labels,
    pub(crate) handler: Box<dyn Any + Send + Sync>,
}
#[derive(Clone)]
enum Registered {
    Inline(Arc<Callback>),
    #[cfg(all(feature = "ctx", feature = "scheduling"))]
    Typed(Arc<Typed>),
}

/// Options for a component-owned inline listener.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ListenerOptions {
    pub once: bool,
    pub prepend: bool,
}

// Cached routes can read visibility without promoting the weak callback
// reference. Only removal changes after publication.
#[derive(Default)]
pub(crate) struct Visibility {
    removed: AtomicBool,
    #[cfg(all(feature = "ctx", feature = "scheduling"))]
    pub(crate) global: bool,
}
impl Visibility {
    fn remove(&self) {
        self.removed.store(true, Ordering::Release);
    }
    #[inline]
    pub(crate) fn available(&self) -> bool {
        !self.removed.load(Ordering::Acquire)
    }
}

pub(crate) struct Listener {
    pub(crate) topic: TopicId,
    #[cfg(all(feature = "contract-metadata", feature = "ctx", feature = "scheduling"))]
    withdrawn: std::sync::OnceLock<std::task::Waker>,
    callback: Mutex<Option<Registered>>,
    #[cfg(all(feature = "ctx", feature = "scheduling"))]
    pub(crate) visibility: Arc<Visibility>,
    // No filtered dispatch or public snapshots in the smaller builds.
    #[cfg(not(all(feature = "ctx", feature = "scheduling")))]
    visibility: Visibility,
    options: ListenerOptions,
}

// A cached route can outlive its owner. Publish final removal here as well
// so that enumeration never has to read a contended callback refcount.
#[cfg(all(feature = "ctx", feature = "scheduling"))]
impl Drop for Listener {
    fn drop(&mut self) {
        self.visibility.remove();
    }
}

impl Listener {
    pub(crate) fn new<T: Topic>(
        callback: impl Fn(&T::Payload) -> StartResult + Send + Sync + 'static,
        options: ListenerOptions,
    ) -> Arc<Self> {
        Arc::new(Self {
            topic: T::ID,
            #[cfg(all(feature = "contract-metadata", feature = "ctx", feature = "scheduling"))]
            withdrawn: Default::default(),
            visibility: Default::default(),
            options,
            callback: Mutex::new(Some(Registered::Inline(Arc::new(move |_, payload| {
                // The catalog and manifest checks establish the topic type.
                callback(payload.downcast_ref::<T::Payload>().expect("event payload"))
            })))),
        })
    }

    #[cfg(feature = "ctx")]
    pub(crate) fn scoped<T: Topic>(
        topic: TopicId,
        callback: impl Fn(Inline<'_>, &T::Payload) -> StartResult + Send + Sync + 'static,
        options: ListenerOptions,
    ) -> Arc<Self> {
        Arc::new(Self {
            topic,
            #[cfg(all(feature = "contract-metadata", feature = "ctx", feature = "scheduling"))]
            withdrawn: Default::default(),
            visibility: Default::default(),
            options,
            callback: Mutex::new(Some(Registered::Inline(Arc::new(
                move |generation, payload| {
                    callback(
                        generation,
                        payload.downcast_ref::<T::Payload>().expect("event payload"),
                    )
                },
            )))),
        })
    }
    pub(crate) fn prepended(&self) -> bool {
        self.options.prepend
    }

    #[cfg(all(feature = "contract-metadata", feature = "ctx", feature = "scheduling"))]
    pub(crate) fn watch(&self, waker: &std::task::Waker) {
        self.withdrawn.get_or_init(|| waker.clone());
    }
    fn notify_withdrawn(&self) {
        #[cfg(all(feature = "contract-metadata", feature = "ctx", feature = "scheduling"))]
        if let Some(w) = self.withdrawn.get() {
            w.wake_by_ref()
        }
    }
    #[inline]
    pub(crate) fn available(&self) -> bool {
        self.visibility.available()
    }
    // The mutex still decides who wins. Publish removal before releasing
    // it, and never call a waker or drop the last callback under this lock.
    fn remove(&self, slot: &mut Option<Registered>) -> Option<Registered> {
        let callback = crate::rules::claim(slot)?;
        self.visibility.remove();
        Some(callback)
    }
    #[inline]
    fn claim(&self) -> Option<Arc<Callback>> {
        let mut slot = self.callback.lock().expect("event listener");
        match slot.as_ref()? {
            Registered::Inline(callback) => {
                let selected = callback.clone();
                if self.options.once {
                    self.remove(&mut slot);
                    drop(slot);
                    self.notify_withdrawn();
                }
                Some(selected)
            }
            #[cfg(all(feature = "ctx", feature = "scheduling"))]
            Registered::Typed(_) => None,
        }
    }
    #[cfg(all(feature = "ctx", feature = "scheduling"))]
    pub(crate) fn typed(
        topic: TopicId,
        labels: crate::service::scoped::Labels,
        handler: Box<dyn Any + Send + Sync>,
        options: ListenerOptions,
    ) -> Arc<Self> {
        Arc::new(Self {
            topic,
            #[cfg(all(feature = "contract-metadata", feature = "ctx", feature = "scheduling"))]
            withdrawn: Default::default(),
            visibility: Default::default(),
            options,
            callback: Mutex::new(Some(Registered::Typed(Arc::new(Typed { labels, handler })))),
        })
    }
    #[cfg(all(feature = "ctx", feature = "scheduling"))]
    pub(crate) fn claim_typed<H: 'static>(&self) -> Result<Option<Arc<Typed>>, EmitError> {
        let mut slot = self.callback.lock().expect("event listener");
        match slot.as_ref() {
            None => Ok(None),
            Some(Registered::Typed(listener)) if listener.handler.is::<H>() => {
                let selected = listener.clone();
                if self.options.once {
                    self.remove(&mut slot);
                    drop(slot);
                    self.notify_withdrawn();
                }
                Ok(Some(selected))
            }
            _ => Err(CallError::Scheduling(crate::ScheduleError::Unsupported).into()),
        }
    }
    pub(crate) fn dispose(&self) -> bool {
        // A callback capture can run arbitrary code when dropped.
        let callback = self.remove(&mut self.callback.lock().expect("event listener"));
        if callback.is_some() {
            self.notify_withdrawn();
        }
        callback.is_some()
    }
}

/// An exact, non-owning registration handle. Dropping it leaves the listener registered.
pub struct ListenerDisposer(pub(crate) Weak<Listener>);

impl ListenerDisposer {
    /// Disable the listener without waiting. A call that already claimed it can finish.
    pub fn dispose(&self) -> bool {
        self.0.upgrade().is_some_and(|listener| listener.dispose())
    }
}

pub(crate) struct ListenerEntry {
    #[cfg(feature = "ctx")]
    pub(crate) owner: Option<crate::service::scoped::ListenerOwner>,
    pub(crate) component: &'static str,
    pub(crate) slot: Weak<Listener>,
    #[cfg(all(feature = "ctx", feature = "scheduling"))]
    pub(crate) visibility: Arc<Visibility>,
}

pub(crate) struct Listeners {
    pub(crate) entries: Box<[ListenerEntry]>,
    #[cfg(feature = "ctx")]
    pub(crate) has_branches: bool,
}

/// The unfiltered path borrows the immutable topic slice. Branch withdrawal
/// and arbitrary user filters are evaluated afresh at snapshot time.
pub(crate) enum Snapshot<'a> {
    Shared(std::slice::Iter<'a, ListenerEntry>),
    #[cfg(feature = "ctx")]
    Selected(std::vec::IntoIter<&'a ListenerEntry>),
}

impl<'a> Iterator for Snapshot<'a> {
    type Item = &'a ListenerEntry;
    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Shared(iter) => iter.next(),
            #[cfg(feature = "ctx")]
            Self::Selected(iter) => iter.next(),
        }
    }
}
impl Listeners {
    pub(crate) fn snapshot(&self) -> Snapshot<'_> {
        #[cfg(feature = "ctx")]
        if self.has_branches {
            let active: Vec<_> = self
                .entries
                .iter()
                .filter(|e| e.owner.as_ref().is_none_or(|owner| owner.active()))
                .collect();
            return Snapshot::Selected(active.into_iter());
        }
        Snapshot::Shared(self.entries.iter())
    }
}

pub(crate) fn dispatch<T: Topic>(
    payload: &T::Payload,
    begin: impl FnOnce() -> Result<Admission, EmitError>,
) -> Result<(), EmitError> {
    let _depth = Depth::enter()?;
    let admission = begin()?;
    let listeners = admission.generation().listeners(T::ID);
    deliver::<T>(
        payload,
        admission.generation(),
        T::ID,
        listeners,
        T::COLLECT_LISTENER_ERRORS,
        #[cfg(all(feature = "ctx", feature = "scheduling"))]
        None,
    )
}

pub(crate) fn dispatch_admitted<T: Topic>(
    topic: TopicId,
    payload: &T::Payload,
    generation: &Arc<Generation>,
    caller: &crate::CallContext<'_>,
) -> Result<(), EmitError> {
    let _depth = Depth::enter()?;
    generation.provider_available(caller.component())?;
    #[cfg(all(feature = "ctx", feature = "scheduling"))]
    let entries = caller.listeners(topic, generation)?;
    #[cfg(not(all(feature = "ctx", feature = "scheduling")))]
    let entries = generation.listeners(topic);
    deliver::<T>(
        payload,
        generation,
        topic,
        entries,
        T::COLLECT_LISTENER_ERRORS,
        #[cfg(all(feature = "ctx", feature = "scheduling"))]
        Some(caller),
    )
}

#[inline]
pub(crate) fn deliver<'a, T: Topic>(
    payload: &T::Payload,
    generation: &Arc<Generation>,
    topic: TopicId,
    listeners: impl Iterator<Item = &'a ListenerEntry>,
    collect_errors: bool,
    #[cfg(all(feature = "ctx", feature = "scheduling"))] caller: Option<&crate::CallContext<'_>>,
) -> Result<(), EmitError> {
    let mut errors = Vec::new();
    for entry in listeners {
        #[cfg(all(feature = "ctx", feature = "scheduling"))]
        if !entry.visibility.available() {
            continue;
        }
        let Some(slot) = entry.slot.upgrade() else {
            continue;
        };
        // Check withdrawal before consuming a one-shot registration.
        #[cfg(not(all(feature = "ctx", feature = "scheduling")))]
        if !slot.available() {
            continue;
        }
        if generation.provider_available(entry.component).is_err() {
            continue;
        }
        // Inline callbacks cannot suspend. Reserve before claiming a once
        // registration, so a busy listener is still available on retry.
        #[cfg(all(feature = "ctx", feature = "scheduling"))]
        let loan = if let Some(source) = caller.filter(|c| c.component() == entry.component)
            && let Some(flag) = source.request.inline
        {
            if flag.swap(true, std::sync::atomic::Ordering::AcqRel) {
                let err = CallError::from(crate::ScheduleError::WouldDeadlock);
                if !collect_errors {
                    return Err(err.into());
                }
                errors.push(err.into());
                continue;
            }
            Some(crate::service::ScopedLoan(flag))
        } else {
            None
        };
        #[cfg(all(feature = "ctx", feature = "scheduling"))]
        let uses_loan = loan.is_some();
        #[cfg(all(not(feature = "ctx"), feature = "scheduling"))]
        let uses_loan = false;
        #[cfg(feature = "scheduling")]
        let pool = generation.listener_pool(entry.component);
        #[cfg(all(feature = "ctx", feature = "scheduling"))]
        let from = caller.and_then(|c| c.request.caller(c.origin));
        #[cfg(all(feature = "ctx", feature = "scheduling"))]
        let mut request = caller.map(|c| c.request.through(&from)).unwrap_or_default();
        #[cfg(all(feature = "ctx", feature = "scheduling"))]
        {
            request.options = request.options.bounded(pool.and_then(|p| p.policy.timeout));
            if request.signal.is_some_and(|s| s.cancelled()) {
                return Err(CallError::from(crate::ScheduleError::Cancelled).into());
            }
            if request.options.expired() {
                return Err(CallError::from(crate::ScheduleError::DeadlineExceeded).into());
            }
        }
        #[cfg(feature = "scheduling")]
        let _permit = match pool
            .filter(|_| !uses_loan)
            .map(crate::scheduling::ServicePool::try_enter)
            .transpose()
        {
            Ok(permit) => permit,
            // The listener may already have run once or been disposed.
            Err(_) if !slot.available() => continue,
            Err(error) if collect_errors => {
                errors.push(CallError::from(error).into());
                continue;
            }
            Err(error) => return Err(CallError::from(error).into()),
        };
        let Some(callback) = slot.claim() else {
            continue;
        };
        #[cfg(all(feature = "ctx", feature = "scheduling"))]
        let flag =
            crate::scheduling::DispatchSlot::continuation(loan.as_ref().map(|guard| guard.0));
        #[cfg(all(feature = "ctx", feature = "scheduling"))]
        let request = {
            let mut next = request.enter(_permit.as_ref());
            if uses_loan {
                next.slot = request.slot;
                next.inline = Some(&flag);
            }
            next
        };
        #[cfg(feature = "ctx")]
        let view = Inline {
            generation,
            #[cfg(feature = "scheduling")]
            receiver: caller
                .and_then(|c| c.meta::<crate::service::dispatch::Receiver>())
                .cloned(),
            #[cfg(feature = "scheduling")]
            request,
        };
        #[cfg(not(feature = "ctx"))]
        let view = generation;
        let result = run_component(|| callback(view, payload));
        // Handle a capture's destructor separately from a panicking callback.
        let release = run_component(|| {
            drop(callback);
            Ok(())
        });
        if let Err(reason) = result.and(release) {
            let error = EmitError::Listener {
                component: entry.component,
                topic,
                reason,
            };
            if !collect_errors {
                return Err(error);
            }
            errors.push(error);
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(EmitError::Aggregate(errors))
    }
}
