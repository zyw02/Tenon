use std::any::{Any, TypeId};
use std::collections::{BTreeMap, VecDeque};
use std::error::Error;
use std::fmt;
use std::future::poll_fn;
use std::marker::PhantomData;
use std::sync::{Arc, Mutex, Weak};
use std::task::{Poll, Waker};
use std::time::Duration;

use crate::EventBatch;
use crate::runtime::{Scope, State, run_component};
use crate::task::TaskOwner;

/// The stable name and major version of a notification topic.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct TopicId {
    pub name: &'static str,
    pub major: u16,
}

impl fmt::Display for TopicId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}@{}", self.name, self.major)
    }
}

pub trait Topic: 'static {
    #[cfg(feature = "contract-metadata")]
    const CODEC: Option<crate::CodecFactory> = None;
    const ID: TopicId;
    const MINOR: u16 = 0;

    /// Declared by typed dispatch modes. A native topic with unknown
    /// callback semantics cannot silently widen its owner's channel.
    #[doc(hidden)]
    const ASYNC_LISTENER: Option<bool> = None;

    /// Cordis 4.2.1 inline notifications visit all live listeners and return
    /// failures in dispatch order. Existing native topics remain fail-fast.
    const COLLECT_LISTENER_ERRORS: bool = false;

    type Payload: Send + Sync + 'static;

    /// Report the payload bytes charged to event history, including owned
    /// allocations when applicable. The default counts its inline Rust value.
    fn retained_bytes(payload: &Self::Payload) -> usize {
        std::mem::size_of_val(payload)
    }
}

/// The native contract a component uses to publish or subscribe.
#[derive(Clone, Copy, Debug)]
pub struct TopicContract {
    #[cfg(feature = "scheduling")]
    pub(crate) async_listener: Option<bool>,
    #[cfg(feature = "contract-metadata")]
    codec: Option<crate::CodecFactory>,
    #[cfg(feature = "contract-metadata")]
    pub minor: u16,
    id: TopicId,
    pub(crate) marker: TypeId,
}

impl TopicContract {
    #[cfg(feature = "contract-metadata")]
    pub fn codec<T: 'static>(&self) -> Option<&'static T> {
        self.codec?().downcast_ref()
    }
    pub fn of<T: Topic>() -> Self {
        Self {
            #[cfg(feature = "scheduling")]
            async_listener: T::ASYNC_LISTENER,
            #[cfg(feature = "contract-metadata")]
            codec: T::CODEC,
            id: T::ID,
            #[cfg(feature = "contract-metadata")]
            minor: T::MINOR,
            marker: TypeId::of::<T>(),
        }
    }

    /// Bind a host-resident payload type to an approved runtime topic.
    #[cfg(feature = "contract-metadata")]
    #[doc(hidden)]
    pub fn at<T: Topic>(id: TopicId, minor: u16) -> Self {
        Self {
            #[cfg(feature = "scheduling")]
            async_listener: T::ASYNC_LISTENER,
            id,
            minor,
            codec: None,
            marker: TypeId::of::<T>(),
        }
    }

    pub fn id(self) -> TopicId {
        self.id
    }

    fn matches<T: Topic>(self, topic: TopicId) -> bool {
        self.id == topic && self.marker == TypeId::of::<T>()
    }
}

/// A component instance's declared access to its scope's events.
#[derive(Clone)]
pub struct ComponentEvents {
    pub(crate) owner: Arc<TaskOwner>,
}

impl ComponentEvents {
    /// Run synchronous listeners inline. This does not publish a buffered message.
    /// A call through a saved handle consumes the normal top-level call quota.
    pub fn emit<T: Topic>(&self, payload: &T::Payload) -> Result<(), crate::EmitError> {
        self.allow::<T>(&self.owner.manifest.emits)?;
        let state = self.state()?;
        crate::inline_event::dispatch::<T>(payload, || {
            state.lock().expect("kernel state").begin_emit(self)
        })
    }

    /// Publish after the component has committed and while it remains available.
    pub fn publish<T: Topic>(&self, payload: T::Payload) -> Result<u64, MessageError> {
        self.publish_at::<T>(T::ID, payload)
    }

    pub(crate) fn publish_at<T: Topic>(
        &self,
        topic: TopicId,
        payload: T::Payload,
    ) -> Result<u64, MessageError> {
        self.allow_at::<T>(topic, &self.owner.manifest.emits)?;
        let state = self.state()?;
        let bytes = T::retained_bytes(&payload).max(std::mem::size_of_val(&payload));
        let payload: Payload = Arc::new(payload);
        let mut wakes = WakeBatch::default();
        let (sequence, displaced) = {
            let mut state = state.lock().expect("kernel state");
            let scope = state.event_scope_mut(self)?;
            let revision = scope.revision();
            let recorded =
                scope
                    .messages
                    .append(topic, revision, self.owner.id.component, &payload, bytes)?;
            scope.event_waits.wake_topic(topic, &mut wakes);
            state.events_changed.notify_all();
            recorded
        };
        drop(wakes);
        // Last references may run a component's destructor.
        drop(displaced);
        Ok(sequence)
    }

    /// Read notifications published since this instance became active.
    pub fn subscribe<T: Topic>(&self) -> Result<MessageSubscription<T>, MessageError> {
        self.subscribe_at::<T>(T::ID)
    }

    pub(crate) fn subscribe_at<T: Topic>(
        &self,
        id: TopicId,
    ) -> Result<MessageSubscription<T>, MessageError> {
        self.allow_at::<T>(id, &self.owner.manifest.observes)?;
        Ok(MessageSubscription {
            events: self.clone(),
            id,
            sequence: None,
            topic: PhantomData,
        })
    }

    /// Observe this scope's committed changes, beginning with this instance's activation.
    pub fn subscribe_lifecycle(&self) -> Result<LifecycleSubscription, MessageError> {
        if !self.owner.manifest.observes_lifecycle {
            return Err(MessageError::LifecycleForbidden(self.owner.id.component));
        }
        Ok(LifecycleSubscription {
            events: self.clone(),
            revision: self.owner.id.revision - 1,
        })
    }

    pub(crate) fn allow<T: Topic>(&self, contracts: &[TopicContract]) -> Result<(), MessageError> {
        self.allow_at::<T>(T::ID, contracts)
    }

    pub(crate) fn allow_at<T: Topic>(
        &self,
        topic: TopicId,
        contracts: &[TopicContract],
    ) -> Result<(), MessageError> {
        if contracts
            .iter()
            .any(|contract| contract.matches::<T>(topic))
        {
            return Ok(());
        }
        Err(MessageError::Forbidden {
            component: self.owner.id.component,
            topic,
        })
    }

    fn state(&self) -> Result<Arc<Mutex<State>>, MessageError> {
        self.owner
            .state
            .upgrade()
            .ok_or(MessageError::Inactive(self.owner.id.component))
    }

    async fn wait_async<R>(
        &self,
        topic: Option<TopicId>,
        mut read: impl FnMut(&Scope) -> Option<R>,
    ) -> Result<R, MessageError> {
        let interest = match topic {
            Some(id) => EventInterest::Topic {
                id,
                owner: self.owner.clone(),
            },
            None => EventInterest::Lifecycle,
        };
        let mut registration = WaitRegistration::new(self.owner.state.clone(), &self.owner.scope);
        poll_fn(|context| {
            // A host waker may run its own code when cloned or dropped.
            let mut waker = Some(context.waker().clone());
            let state = self.state()?;
            let mut state = state.lock().expect("kernel state");
            let scope = state.event_scope_mut(self)?;
            if let Some(result) = read(scope) {
                return Poll::Ready(Ok(result));
            }
            registration
                .register(&mut scope.event_waits, &interest, &mut waker)
                .map_err(MessageError::AsyncWaitLimit)?;
            Poll::Pending
        })
        .await
    }
}

pub(crate) struct WaitRegistration<'a> {
    state: Weak<Mutex<State>>,
    scope: &'a str,
    identity: Option<Arc<()>>,
}

impl<'a> WaitRegistration<'a> {
    pub(crate) fn new(state: Weak<Mutex<State>>, scope: &'a str) -> Self {
        Self {
            state,
            scope,
            identity: None,
        }
    }

    pub(crate) fn register(
        &mut self,
        waits: &mut EventWaits,
        interest: &EventInterest,
        waker: &mut Option<Waker>,
    ) -> Result<(), usize> {
        let identity = self.identity.get_or_insert_with(|| Arc::new(()));
        waits.register(identity, interest, waker)
    }
}

impl Drop for WaitRegistration<'_> {
    fn drop(&mut self) {
        if let Some(identity) = &self.identity
            && let Some(state) = self.state.upgrade()
        {
            let removed = state
                .lock()
                .expect("kernel state")
                .remove_event_wait(self.scope, identity);
            drop(removed);
        }
    }
}

pub struct MessageSubscription<T: Topic> {
    events: ComponentEvents,
    id: TopicId,
    sequence: Option<u64>,
    topic: PhantomData<fn() -> T>,
}

impl<T: Topic> MessageSubscription<T> {
    /// Read available messages without waiting. A gap and the remaining
    /// messages are returned together when bounded history has expired.
    pub fn poll(&mut self) -> Result<MessageBatch<T>, MessageError> {
        self.wait(Duration::ZERO)
    }

    /// Wait up to the budget for new messages. Loss of the owning instance
    /// wakes the reader. A batch without messages or a gap marks a timeout.
    pub fn wait(&mut self, budget: Duration) -> Result<MessageBatch<T>, MessageError> {
        let state = self.events.state()?;
        let activation = self.events.owner.id.revision;
        let (records, skipped) = {
            let state = state.lock().expect("kernel state");
            let signal = state.events_changed.clone();
            let (state, _) = signal
                .wait_timeout_while(state, budget, |state| {
                    state.event_scope(&self.events).is_ok_and(|scope| {
                        !scope.messages.ready(self.id, activation, self.sequence)
                    })
                })
                .expect("kernel state");
            state
                .event_scope(&self.events)?
                .messages
                .read(self.id, activation, self.sequence)
        };
        self.finish(records, skipped)
    }

    /// Wait on the host's executor. Dropping the future releases the wait
    /// registration and leaves the subscription usable at the same position.
    pub async fn wait_async(&mut self) -> Result<MessageBatch<T>, MessageError> {
        let activation = self.events.owner.id.revision;
        let sequence = self.sequence;
        let (records, skipped) = self
            .events
            .wait_async(Some(self.id), |scope| {
                scope
                    .messages
                    .ready(self.id, activation, sequence)
                    .then(|| scope.messages.read(self.id, activation, sequence))
            })
            .await?;
        self.finish(records, skipped)
    }

    fn finish(
        &mut self,
        records: Vec<Record>,
        skipped: Option<u64>,
    ) -> Result<MessageBatch<T>, MessageError> {
        let messages = records
            .into_iter()
            .map(|record| Message::from_record(record, self.id))
            .collect::<Result<Vec<_>, _>>()?;
        self.sequence = messages
            .last()
            .map(|last| last.sequence)
            .or(skipped)
            .or(self.sequence);
        Ok(MessageBatch {
            lagged: skipped.is_some(),
            messages,
        })
    }
}

pub struct LifecycleSubscription {
    events: ComponentEvents,
    revision: u64,
}

impl LifecycleSubscription {
    pub fn poll(&mut self) -> Result<EventBatch, MessageError> {
        self.wait(Duration::ZERO)
    }

    /// Wait up to the budget for an assembly change or withdrawal.
    pub fn wait(&mut self, budget: Duration) -> Result<EventBatch, MessageError> {
        let state = self.events.state()?;
        let state = state.lock().expect("kernel state");
        let signal = state.events_changed.clone();
        let (state, _) = signal
            .wait_timeout_while(state, budget, |state| {
                state
                    .event_scope(&self.events)
                    .is_ok_and(|scope| scope.revision() <= self.revision)
            })
            .expect("kernel state");
        Ok(state
            .event_scope(&self.events)?
            .poll_events(&mut self.revision))
    }

    /// Await the next committed change or loss of this instance's event access.
    pub async fn wait_async(&mut self) -> Result<EventBatch, MessageError> {
        let revision = &mut self.revision;
        self.events
            .wait_async(None, |scope| {
                (scope.revision() > *revision).then(|| scope.poll_events(revision))
            })
            .await
    }
}

pub struct MessageBatch<T: Topic> {
    pub lagged: bool,
    pub messages: Vec<Message<T>>,
}

pub struct Message<T: Topic> {
    pub sequence: u64,
    pub revision: u64,
    pub publisher: &'static str,
    pub payload: Arc<T::Payload>,
}

impl<T: Topic> Message<T> {
    fn from_record(record: Record, topic: TopicId) -> Result<Self, MessageError> {
        Ok(Self {
            sequence: record.sequence,
            revision: record.revision,
            publisher: record.publisher,
            payload: record
                .payload
                .downcast()
                .map_err(|_| MessageError::TypeMismatch(topic))?,
        })
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum MessageError {
    Forbidden {
        component: &'static str,
        topic: TopicId,
    },
    LifecycleForbidden(&'static str),
    Inactive(&'static str),
    Withdrawn(&'static str),
    AsyncWaitLimit(usize),
    PayloadLimit {
        topic: TopicId,
        bytes: usize,
        limit: usize,
    },
    SequenceExhausted(TopicId),
    TypeMismatch(TopicId),
}

impl fmt::Display for MessageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Forbidden { component, topic } => {
                write!(f, "{component} did not declare this operation on {topic}")
            }
            Self::LifecycleForbidden(component) => {
                write!(f, "{component} did not declare a lifecycle subscription")
            }
            Self::Inactive(component) => write!(f, "{component} is not the active instance"),
            Self::Withdrawn(component) => write!(f, "{component} was withdrawn"),
            Self::AsyncWaitLimit(limit) => {
                write!(f, "scope async event wait limit of {limit} reached")
            }
            Self::PayloadLimit {
                topic,
                bytes,
                limit,
            } => {
                write!(
                    f,
                    "{topic} payload of {bytes} bytes exceeds the scope limit of {limit}"
                )
            }
            Self::SequenceExhausted(topic) => {
                write!(f, "message sequence exhausted while publishing {topic}")
            }
            Self::TypeMismatch(topic) => write!(f, "different Rust contract for {topic}"),
        }
    }
}

impl Error for MessageError {}

struct EventWaiter {
    identity: Arc<()>,
    interest: EventInterest,
    waker: Waker,
}

#[derive(Clone)]
pub(crate) enum EventInterest {
    Lifecycle,
    Retirement,
    Topic { id: TopicId, owner: Arc<TaskOwner> },
}

pub(crate) struct EventWaits {
    waiting: Vec<EventWaiter>,
    limit: usize,
}

impl EventWaits {
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            waiting: Vec::new(),
            limit,
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.waiting.len()
    }

    fn register(
        &mut self,
        identity: &Arc<()>,
        interest: &EventInterest,
        waker: &mut Option<Waker>,
    ) -> Result<(), usize> {
        if let Some(current) = self
            .waiting
            .iter_mut()
            .find(|entry| Arc::ptr_eq(&entry.identity, identity))
        {
            *waker = Some(std::mem::replace(
                &mut current.waker,
                waker.take().expect("poll waker"),
            ));
        } else {
            if self.waiting.len() == self.limit {
                return Err(self.limit);
            }
            self.waiting.push(EventWaiter {
                identity: identity.clone(),
                interest: interest.clone(),
                waker: waker.take().expect("poll waker"),
            });
        }
        Ok(())
    }

    pub(crate) fn remove(&mut self, identity: &Arc<()>) -> Option<Waker> {
        let position = self
            .waiting
            .iter()
            .position(|entry| Arc::ptr_eq(&entry.identity, identity))?;
        Some(self.waiting.swap_remove(position).waker)
    }

    fn wake_topic(&mut self, topic: TopicId, wakes: &mut WakeBatch) {
        wakes.extend(
            self.waiting
                .extract_if(.., |entry| {
                    matches!(&entry.interest, EventInterest::Topic { id, .. } if *id == topic)
                })
                .map(|entry| entry.waker),
        );
    }

    pub(crate) fn wake_revision(&mut self, wakes: &mut WakeBatch) {
        wakes.extend(
            self.waiting
                .extract_if(.., |entry| match &entry.interest {
                    EventInterest::Lifecycle => true,
                    EventInterest::Retirement => false,
                    EventInterest::Topic { owner, .. } => owner.is_cancelled(),
                })
                .map(|entry| entry.waker),
        );
    }

    pub(crate) fn wake_retirement(&mut self, wakes: &mut WakeBatch) {
        wakes.extend(
            self.waiting
                .extract_if(.., |entry| {
                    matches!(entry.interest, EventInterest::Retirement)
                })
                .map(|entry| entry.waker),
        );
    }

    pub(crate) fn wake_all(&mut self, wakes: &mut WakeBatch) {
        wakes.extend(self.waiting.drain(..).map(|entry| entry.waker));
    }
}

/// Declare before acquiring state so unwinding and early returns wake off-lock.
#[derive(Default)]
pub(crate) struct WakeBatch {
    // A permit normally wakes exactly one waiter. Keep it inline without
    // invoking host code until the lock has been released.
    first: Option<Waker>,
    rest: Vec<Waker>,
}

impl WakeBatch {
    pub(crate) fn is_empty(&self) -> bool {
        self.first.is_none()
    }

    fn extend(&mut self, mut more: impl Iterator<Item = Waker>) {
        if self.first.is_none() {
            self.first = more.next();
        }
        self.rest.extend(more);
    }

    pub(crate) fn push(&mut self, waker: Waker) {
        if self.first.is_none() {
            self.first = Some(waker);
        } else {
            self.rest.push(waker);
        }
    }
}

impl Drop for WakeBatch {
    fn drop(&mut self) {
        let Some(first) = self.first.take() else {
            return;
        };
        for waker in std::iter::once(first).chain(self.rest.drain(..)) {
            let _ = run_component(|| {
                waker.wake();
                Ok(())
            });
        }
    }
}

type Payload = Arc<dyn Any + Send + Sync>;

#[derive(Clone)]
struct Record {
    order: u64,
    sequence: u64,
    revision: u64,
    publisher: &'static str,
    payload: Payload,
    bytes: usize,
}

#[derive(Default)]
struct TopicJournal {
    records: VecDeque<Record>,
    // The last discarded event suffices because revisions and sequences
    // both increase within the topic.
    discarded: Option<(u64, u64)>,
}

impl TopicJournal {
    fn latest(&self) -> Option<(u64, u64)> {
        self.records
            .back()
            .map(|record| (record.sequence, record.revision))
            .or(self.discarded)
    }
}

#[derive(Clone, Copy)]
pub(crate) struct MessageLimits {
    pub(crate) per_topic: usize,
    pub(crate) per_scope: usize,
    pub(crate) payload_bytes: Option<usize>,
}

pub(crate) struct Messages {
    topics: BTreeMap<TopicId, TopicJournal>,
    history: BTreeMap<u64, TopicId>,
    last_order: u64,
    retained_bytes: usize,
    limits: MessageLimits,
}

impl Messages {
    pub(crate) fn new(limits: MessageLimits) -> Self {
        Self {
            topics: BTreeMap::new(),
            history: BTreeMap::new(),
            last_order: 0,
            retained_bytes: 0,
            limits,
        }
    }

    pub(crate) fn retained_messages(&self) -> usize {
        self.history.len()
    }

    pub(crate) fn accounted_payload_bytes(&self) -> Option<usize> {
        self.limits.payload_bytes.map(|_| self.retained_bytes)
    }

    fn append(
        &mut self,
        topic: TopicId,
        revision: u64,
        publisher: &'static str,
        payload: &Payload,
        bytes: usize,
    ) -> Result<(u64, Vec<Record>), MessageError> {
        if let Some(limit) = self.limits.payload_bytes
            && bytes > limit
        {
            return Err(MessageError::PayloadLimit {
                topic,
                bytes,
                limit,
            });
        }
        let sequence = self
            .topics
            .get(&topic)
            .and_then(TopicJournal::latest)
            .map_or(0, |(sequence, _)| sequence)
            .checked_add(1)
            .ok_or(MessageError::SequenceExhausted(topic))?;
        let order = self
            .last_order
            .checked_add(1)
            .ok_or(MessageError::SequenceExhausted(topic))?;
        let mut displaced = Vec::new();
        if self
            .topics
            .get(&topic)
            .is_some_and(|journal| journal.records.len() == self.limits.per_topic)
        {
            displaced.push(self.evict(topic));
        }
        while self.history.len() == self.limits.per_scope
            || self
                .limits
                .payload_bytes
                .is_some_and(|limit| self.retained_bytes > limit - bytes)
        {
            let &oldest = self.history.values().next().expect("retained message");
            displaced.push(self.evict(oldest));
        }
        let bytes = self.limits.payload_bytes.map_or(0, |_| bytes);
        self.retained_bytes += bytes;
        self.last_order = order;
        self.history.insert(order, topic);
        self.topics
            .entry(topic)
            .or_default()
            .records
            .push_back(Record {
                order,
                sequence,
                revision,
                publisher,
                payload: payload.clone(),
                bytes,
            });
        Ok((sequence, displaced))
    }

    fn evict(&mut self, topic: TopicId) -> Record {
        let journal = self.topics.get_mut(&topic).expect("retained topic");
        let record = journal.records.pop_front().expect("retained message");
        journal.discarded = Some((record.sequence, record.revision));
        self.history.remove(&record.order);
        self.retained_bytes -= record.bytes;
        record
    }

    fn read(
        &self,
        topic: TopicId,
        activation: u64,
        sequence: Option<u64>,
    ) -> (Vec<Record>, Option<u64>) {
        let Some(journal) = self.topics.get(&topic) else {
            return (Vec::new(), None);
        };
        let records = journal
            .records
            .iter()
            .filter(|record| {
                record.revision >= activation && sequence.is_none_or(|seen| record.sequence > seen)
            })
            .cloned()
            .collect();
        let skipped = journal.discarded.and_then(|(discarded, revision)| {
            (revision >= activation && sequence.is_none_or(|seen| discarded > seen))
                .then_some(discarded)
        });
        (records, skipped)
    }

    fn ready(&self, topic: TopicId, activation: u64, sequence: Option<u64>) -> bool {
        self.topics
            .get(&topic)
            .and_then(TopicJournal::latest)
            .is_some_and(|(latest, revision)| {
                revision >= activation && sequence.is_none_or(|seen| latest > seen)
            })
    }

    pub(crate) fn detach(&mut self) -> Self {
        std::mem::replace(self, Self::new(self.limits))
    }

    pub(crate) fn purge(self) -> usize {
        let mut failures = 0;
        for record in self
            .topics
            .into_values()
            .flat_map(|journal| journal.records)
        {
            if run_component(|| {
                drop(record);
                Ok(())
            })
            .is_err()
            {
                failures += 1;
            }
        }
        failures
    }
}
