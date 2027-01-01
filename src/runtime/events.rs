//! Check event owners and track subscriptions across scope revisions.

use std::future::poll_fn;
use std::sync::{Arc, Weak};
use std::task::{Poll, Waker};

use super::{Admission, Kernel, Scope, ScopeStatus, State};

use crate::inline_event::EmitError;
use crate::message::{EventInterest, WaitRegistration, WakeBatch};
use crate::task::TaskOwner;
use crate::{
    CallError, CommitEvent, ComponentEvents, EventBatch, EventCursor, EventError, EventWaitError,
    MessageError, RegistrySnapshot, ScopePhase,
};

impl State {
    pub(crate) fn event_scope(&self, events: &ComponentEvents) -> Result<&Scope, MessageError> {
        let scope = self
            .scopes
            .get(events.owner.scope.as_ref())
            .ok_or(MessageError::Inactive(events.owner.id.component))?;
        scope.check_event_access(&events.owner)?;
        Ok(scope)
    }

    pub(crate) fn begin_emit(&self, events: &ComponentEvents) -> Result<Admission, EmitError> {
        // One view lookup and one admission under State. A second access
        // check would take the same gate lock twice for every notification.
        let id = events.owner.id.component;
        let scope = self
            .scopes
            .get(events.owner.scope.as_ref())
            .ok_or(MessageError::Inactive(id))?;
        let generation = scope
            .generation_for(&events.owner)
            .ok_or(MessageError::Inactive(id))?;
        generation
            .admit(id, scope.call_quota.as_ref(), self.call_quota.as_ref())
            .map_err(|error| match error {
                CallError::Withdrawn(_) => MessageError::Withdrawn(id).into(),
                CallError::Retired => MessageError::Inactive(id).into(),
                other => other.into(),
            })
    }

    pub(crate) fn event_scope_mut(
        &mut self,
        events: &ComponentEvents,
    ) -> Result<&mut Scope, MessageError> {
        let scope = self
            .scopes
            .get_mut(events.owner.scope.as_ref())
            .ok_or(MessageError::Inactive(events.owner.id.component))?;
        scope.check_event_access(&events.owner)?;
        Ok(scope)
    }

    pub(crate) fn remove_event_wait(&mut self, scope: &str, identity: &Arc<()>) -> Option<Waker> {
        self.scopes.get_mut(scope)?.event_waits.remove(identity)
    }
}

impl Scope {
    fn has_event_identity(&self) -> bool {
        self.explicitly_opened || self.revision() != 0 || self.phase != ScopePhase::Open
    }

    fn bind_event_cursor(&self, expected: &mut Option<Weak<()>>) -> Result<(), EventError> {
        if expected.is_some() || self.has_event_identity() {
            let incarnation = Arc::downgrade(&self.identity);
            let expected = expected.get_or_insert_with(|| incarnation.clone());
            if !expected.ptr_eq(&incarnation) || self.phase != ScopePhase::Open {
                return Err(EventError::ScopeClosed);
            }
        }
        Ok(())
    }

    fn check_event_access(&self, owner: &TaskOwner) -> Result<(), MessageError> {
        let id = owner.id.component;
        let generation = self
            .generation_for(owner)
            .ok_or(MessageError::Inactive(id))?;
        generation
            .gate
            .state
            .lock()
            .expect("call gate")
            .check_open(id)
            .map_err(|error| match error {
                CallError::Withdrawn(_) => MessageError::Withdrawn(id),
                _ => MessageError::Inactive(id),
            })
    }

    pub(super) fn record(&mut self, event: CommitEvent, wakes: &mut WakeBatch) {
        self.epoch = Arc::new(());
        if self.events.len() == self.limits.lifecycle_history.get() {
            self.events.pop_front();
        }
        self.events.push_back(event);
        self.wake_startups(wakes);
    }

    pub(crate) fn poll_events(&self, revision: &mut u64) -> EventBatch {
        if self
            .events
            .front()
            .is_some_and(|first| *revision < first.revision - 1)
        {
            let status = self.status();
            *revision = status.revision;
            return EventBatch::Resync(status);
        }
        let events: Vec<_> = self
            .events
            .iter()
            .filter(|event| event.revision > *revision)
            .cloned()
            .collect();
        if let Some(last) = events.last() {
            *revision = last.revision;
        }
        EventBatch::Events(events)
    }
}

impl Kernel {
    /// Active subscriber owners at one checked revision. Reporting a name
    /// conveys no callback, service handle, or authority to run the listener.
    #[cfg(all(feature = "contract-metadata", feature = "ctx", feature = "scheduling"))]
    pub fn listener_components_at(
        &self,
        snapshot: &RegistrySnapshot,
        topic: crate::TopicId,
    ) -> Result<Vec<&'static str>, crate::StaleRegistry> {
        self.watch_listener_components_at(snapshot, topic, None)
    }

    /// The scope owner can supply one stable wake target per listener.
    /// A once handler or manual disposal invalidates its advertisement even
    /// without a registry commit. The first waker is retained for its lifetime.
    #[cfg(all(feature = "contract-metadata", feature = "ctx", feature = "scheduling"))]
    pub fn watch_listener_components_at(
        &self,
        snapshot: &RegistrySnapshot,
        topic: crate::TopicId,
        withdrawn: Option<&std::task::Waker>,
    ) -> Result<Vec<&'static str>, crate::StaleRegistry> {
        let state = self.core.state.lock().expect("kernel state");
        let scope = state
            .scopes
            .get(snapshot.scope())
            .filter(|s| s.matches_registry(snapshot))
            .ok_or(crate::StaleRegistry)?;
        let Some(current) = scope.active.as_ref() else {
            return Ok(Vec::new());
        };
        if !current.parents_current() {
            return Ok(Vec::new());
        }
        let activity = current.gate.state.lock().expect("call gate");
        Ok(current
            .listeners(topic)
            .filter(|entry| {
                !activity.withdrawn.contains(entry.component)
                    && entry.slot.upgrade().is_some_and(|slot| {
                        if let Some(w) = withdrawn {
                            slot.watch(w);
                        }
                        slot.available()
                    })
            })
            .map(|entry| entry.component)
            .collect())
    }

    /// Start from the current scope status and observe later revisions.
    /// Use [Self::subscribe_registry] to start from the full registry instead.
    pub fn subscribe(&self, scope: &str) -> (ScopeStatus, EventCursor) {
        let state = self.core.state.lock().expect("kernel state");
        let current = state.scopes.get(scope);
        let status = current.map_or_else(ScopeStatus::default, Scope::status);
        let incarnation = current
            .filter(|scope| scope.has_event_identity())
            .map(|scope| Arc::downgrade(&scope.identity));
        let cursor = self.event_cursor(scope, status.revision, incarnation);
        (status, cursor)
    }

    /// Read the full registry and subscribe to later lifecycle revisions
    /// of that same scope in one operation.
    ///
    /// An explicitly opened empty scope starts at revision zero. Returns
    /// `None` if the scope has no registry yet or is closing. If history
    /// expires, call this again to get a fresh registry and matching cursor.
    pub fn subscribe_registry(&self, scope: &str) -> Option<(RegistrySnapshot, EventCursor)> {
        let state = self.core.state.lock().expect("kernel state");
        let current = state
            .scopes
            .get(scope)
            .filter(|scope| scope.phase == ScopePhase::Open)?;
        let registry = current.registry(scope)?;
        let cursor =
            self.event_cursor(scope, registry.revision, Some(registry.incarnation.clone()));
        Some((registry, cursor))
    }

    fn event_cursor(
        &self,
        scope: &str,
        revision: u64,
        incarnation: Option<Weak<()>>,
    ) -> EventCursor {
        EventCursor {
            owner: Arc::downgrade(&self.core.identity),
            scope: scope.to_owned(),
            incarnation,
            revision,
        }
    }

    /// Read pending commit notifications without running subscriber code in the kernel.
    pub fn poll_events(&self, cursor: &mut EventCursor) -> Result<EventBatch, EventError> {
        self.check_event_cursor(cursor)?;
        let state = self.core.state.lock().expect("kernel state");
        let Some(scope) = state.scopes.get(&cursor.scope) else {
            return if cursor.incarnation.is_some() {
                Err(EventError::ScopeClosed)
            } else {
                Ok(EventBatch::Events(Vec::new()))
            };
        };
        scope.bind_event_cursor(&mut cursor.incarnation)?;
        Ok(scope.poll_events(&mut cursor.revision))
    }

    /// Await lifecycle changes on the caller's executor. Open the scope
    /// explicitly to await its first commit. An unopened scope cannot
    /// reserve wait capacity.
    ///
    /// Shares the scope's asynchronous wait limit with components. Dropping
    /// the future releases its wait slot without advancing the cursor.
    pub async fn wait_events_async(
        &self,
        cursor: &mut EventCursor,
    ) -> Result<EventBatch, EventWaitError> {
        self.check_event_cursor(cursor)?;
        let name = &cursor.scope;
        let incarnation = &mut cursor.incarnation;
        let revision = &mut cursor.revision;
        let mut registration = WaitRegistration::new(Arc::downgrade(&self.core.state), name);
        poll_fn(|context| {
            // The executor's waker may run code when cloned or dropped.
            let mut waker = Some(context.waker().clone());
            let mut state = self.core.state.lock().expect("kernel state");
            let scope = state.scopes.get_mut(name).ok_or_else(|| {
                if incarnation.is_some() {
                    EventWaitError::from(EventError::ScopeClosed)
                } else {
                    EventWaitError::ScopeNotOpen
                }
            })?;
            scope.bind_event_cursor(incarnation)?;
            if incarnation.is_none() {
                return Poll::Ready(Err(EventWaitError::ScopeNotOpen));
            }
            if scope.revision() > *revision {
                return Poll::Ready(Ok(scope.poll_events(revision)));
            }
            registration
                .register(
                    &mut scope.event_waits,
                    &EventInterest::Lifecycle,
                    &mut waker,
                )
                .map_err(EventWaitError::AsyncWaitLimit)?;
            Poll::Pending
        })
        .await
    }

    fn check_event_cursor(&self, cursor: &EventCursor) -> Result<(), EventError> {
        if !cursor.owner.ptr_eq(&Arc::downgrade(&self.core.identity)) {
            return Err(EventError::ForeignKernel);
        }
        Ok(())
    }
}
