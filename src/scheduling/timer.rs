//! One lazy timer per kernel. The timer never owns the provider or a callback.
use super::{BTreeMap, ScheduleError};
use crate::message::WakeBatch;
use std::collections::VecDeque;
use std::future::{Future, poll_fn};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Poll, Waker};
use std::time::{Duration, Instant};

#[cfg(test)]
mod claim;

type Key = (Instant, u64);

// Workers can register a long budget out of order. Keep it from
// taking over the run used for short waits, even across bursts.
// Expiry still compares the full (deadline, ticket) across both.
enum Kind {
    Alarm,
    Budget,
}

#[derive(Default)]
struct Queue {
    runs: [Run; 2],
    other: BTreeMap<Key, Waker>,
}

#[derive(Default)]
struct Run {
    ordered: VecDeque<(Key, Option<Waker>)>,
    holes: usize,
}

impl Queue {
    fn is_empty(&self) -> bool {
        self.other.is_empty() && self.runs.iter().all(|run| run.ordered.is_empty())
    }

    fn first(&self) -> Option<Key> {
        self.runs
            .iter()
            .filter_map(|run| run.ordered.front().map(|entry| entry.0))
            .chain(self.other.first_key_value().map(|(&key, _)| key))
            .min()
    }

    fn insert(&mut self, key: Key, waker: Waker, kind: Kind) -> bool {
        // Fix only small inversions under the shared lock. Stop before
        // moving more than eight entries, regardless of queue depth.
        const MAX_SHIFT: usize = 8;
        let run = &mut self.runs[kind as usize];
        let mut pos = run.ordered.len();
        while pos != 0 && key < run.ordered[pos - 1].0 {
            if run.ordered.len() - pos == MAX_SHIFT {
                self.other.insert(key, waker);
                return self.first() == Some(key);
            }
            pos -= 1;
        }
        run.ordered.insert(pos, (key, Some(waker)));
        pos == 0 && self.first() == Some(key)
    }

    // Both runs have live ends. If only ordinary waits are due, their
    // prefix is already in global order, including equal-time tickets.
    // Leave the actual wakeups to the driver after it releases the lock.
    fn claim(&mut self, now: Instant, wakes: &mut WakeBatch) {
        let [waits, budgets] = &mut self.runs;
        if budgets.ordered.front().is_none_or(|(key, _)| key.0 > now)
            && self
                .other
                .first_key_value()
                .is_none_or(|(key, _)| key.0 > now)
        {
            while let Some((_, waker)) = waits.ordered.pop_front_if(|(key, _)| key.0 <= now) {
                match waker {
                    Some(waker) => wakes.push(waker),
                    None => waits.holes -= 1,
                }
            }
            waits.trim();
            return;
        }
        while let Some(key) = self.first() {
            if key.0 > now {
                break;
            }
            wakes.push(self.remove(&key).expect("live deadline"));
        }
    }

    fn remove(&mut self, key: &Key) -> Option<Waker> {
        self.runs
            .iter_mut()
            .find_map(|run| run.remove(key))
            .or_else(|| self.other.remove(key))
    }
}

impl Run {
    fn tail(&self) -> Option<Key> {
        self.ordered.back().map(|entry| entry.0)
    }

    // A middle cancellation releases the waker immediately. Compact only
    // after enough cancellations to pay for a scan, even if the first alarm
    // remains live indefinitely. Keep a small buffer for the next burst.
    fn trim(&mut self) {
        if self.holes != 0 {
            while matches!(self.ordered.front(), Some((_, None))) {
                self.ordered.pop_front();
                self.holes -= 1;
            }
            while matches!(self.ordered.back(), Some((_, None))) {
                self.ordered.pop_back();
                self.holes -= 1;
            }
            if self.holes > self.ordered.len() - self.holes + 32 {
                self.ordered.retain(|(_, w)| w.is_some());
                self.holes = 0;
            }
        }
        let len = self.ordered.len();
        if self.ordered.capacity() > (4 * len).max(1024) {
            self.ordered.shrink_to((2 * len).max(1024));
        }
    }

    fn remove(&mut self, key: &Key) -> Option<Waker> {
        // Expiry drains at the front. Other removals are exact ticket
        // cancellations, including a late cancellation after a driver claim.
        let (front, _) = self.ordered.front()?;
        if key < front {
            return None;
        }
        if key == front {
            let (_, waker) = self.ordered.pop_front()?;
            self.trim();
            return waker;
        }
        if self.tail()? < *key {
            return None;
        }
        if let Ok(index) = self.ordered.binary_search_by_key(key, |entry| entry.0) {
            let waker = self.ordered[index].1.take()?;
            self.holes += 1;
            self.trim();
            return Some(waker);
        }
        None
    }
}

#[derive(Default)]
struct State {
    next: u64,
    active: bool,
    timers: Queue,
}

#[cfg(feature = "ctx")]
pub(crate) type WaitTimer = dyn Fn(Instant) -> crate::ServiceFuture<'static, ()> + Send + Sync;

#[cfg(feature = "ctx")]
pub(super) enum WaitAlarm {
    Shared(Alarm),
    Host(crate::ServiceFuture<'static, ()>),
}

struct Timers {
    #[cfg(feature = "ctx")]
    wait_timer: Option<Box<WaitTimer>>,
    changed: Condvar,
    state: Mutex<State>,
    epoch: Instant,
    // No live timer has a deadline strictly before this tick. Only the
    // driver and register() write this hint, both under the timer lock.
    drained_before: AtomicU64,
}

impl Default for Timers {
    fn default() -> Self {
        Self {
            #[cfg(feature = "ctx")]
            wait_timer: None,
            changed: Condvar::new(),
            state: Mutex::default(),
            epoch: Instant::now(),
            drained_before: AtomicU64::new(0),
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct Clock(Arc<Timers>);

pub(super) struct Alarm {
    clock: Clock,
    key: Key,
}

// One observer per scheduled operation. Keep it outside the queue and
// permit so handoff, quota retries and a timeout during execution cannot
// lose or double count an expiry. The timer thread never owns this borrow.
struct Budget<'a, 'c> {
    clock: &'c Clock,
    end: Option<Instant>,
    pool: Option<(&'a super::ServicePool, &'a super::WaitCharge)>,
    // The clock and immutable deadline are already pinned by this budget.
    // A suspended call only needs the unique ticket and waker identity.
    alarm: Option<(u64, Waker)>,
}

// A borrowed waker may use a different vtable from its clone. Check
// the cheap borrowed identity first, then compare owned identities
// before moving a live registration. A mismatch still requires rearming.
pub(super) fn replacement_waker(old: Option<&Waker>, current: &Waker) -> Option<Waker> {
    if old.is_some_and(|w| w.will_wake(current)) {
        return None;
    }
    let owned = current.clone();
    (!old.is_some_and(|w| w.will_wake(&owned))).then_some(owned)
}

impl Budget<'_, '_> {
    fn watch(&mut self, at: Instant, waker: &Waker) -> Result<(), ScheduleError> {
        let old = self.alarm.as_ref().map(|(_, task)| task);
        let Some(task) = replacement_waker(old, waker) else {
            return Ok(());
        };
        let ticket = self.clock.register(at, waker.clone(), Kind::Budget)?;
        if let Some((old, _task)) = self.alarm.replace((ticket, task)) {
            self.clock.0.cancel(&(at, old));
        }
        Ok(())
    }

    fn finish(&mut self, expired: bool) {
        if let Some((pool, wait)) = self.pool.take() {
            if expired {
                pool.record_expiry();
            } else if wait.pending() {
                pool.record_wait_cancellation();
            }
        }
        if let Some((ticket, _task)) = self.alarm.take() {
            self.clock
                .0
                .cancel(&(self.end.expect("armed deadline"), ticket));
        }
    }
}

impl Drop for Budget<'_, '_> {
    fn drop(&mut self) {
        // A parent may drop a suspended child after their common deadline
        // without ever polling the child again.
        if self.pool.is_some() || self.alarm.is_some() {
            self.finish(self.pool.is_some() && self.end.is_some_and(|at| Instant::now() >= at));
        }
    }
}

impl Clock {
    #[cfg(feature = "ctx")]
    pub(crate) fn with_wait_timer(wait_timer: Option<Box<WaitTimer>>) -> Self {
        Self(Arc::new(Timers {
            wait_timer,
            ..Timers::default()
        }))
    }

    // Only the wake source is replaceable. The enclosing wait owns
    // cancellation, the absolute deadline and all scheduling evidence.
    #[cfg(feature = "ctx")]
    pub(super) fn poll_wait(
        &self,
        alarm: &mut Option<WaitAlarm>,
        at: Instant,
        is_limit: bool,
        moved: bool,
        cx: &mut std::task::Context<'_>,
    ) -> Result<Poll<()>, ScheduleError> {
        if alarm.is_none()
            && !is_limit
            && let Some(make) = &self.0.wait_timer
        {
            *alarm = Some(WaitAlarm::Host(make(at)));
        }
        match alarm {
            Some(WaitAlarm::Shared(ticket)) => {
                if moved {
                    *ticket = self.arm(at, cx.waker().clone())?;
                }
                return Ok(Poll::Pending);
            }
            Some(WaitAlarm::Host(timer)) => {
                if timer.as_mut().poll(cx).is_pending() {
                    return Ok(Poll::Pending);
                }
                if Instant::now() >= at {
                    return Ok(Poll::Ready(()));
                }
                // Never poll a finished future twice or loop on early
                // readiness. Let the shared clock cover the remainder.
            }
            None => {}
        }
        *alarm = Some(WaitAlarm::Shared(self.arm(at, cx.waker().clone())?));
        Ok(Poll::Pending)
    }

    pub(super) fn arm(&self, deadline: Instant, waker: Waker) -> Result<Alarm, ScheduleError> {
        let ticket = self.register(deadline, waker, Kind::Alarm)?;
        Ok(Alarm {
            clock: self.clone(),
            key: (deadline, ticket),
        })
    }

    fn register(&self, deadline: Instant, waker: Waker, kind: Kind) -> Result<u64, ScheduleError> {
        let mut s = self.0.state.lock().expect("deadline clock");
        s.next = s
            .next
            .checked_add(1)
            .ok_or(ScheduleError::ExecutorUnavailable)?;
        if !s.active {
            let timers = self.0.clone();
            std::thread::Builder::new()
                .name("deadlines".into())
                .spawn(move || timers.drive())
                .map_err(|_| ScheduleError::ExecutorUnavailable)?;
            s.active = true;
        }
        let key = (deadline, s.next);
        // Even an already expired timer must be cancellable until the
        // driver has claimed it. Publish the rollback before returning
        // this alarm, so its own Drop cannot observe the previous hint.
        let tick = self.0.tick(deadline);
        if tick < self.0.drained_before.load(Relaxed) {
            self.0.drained_before.store(tick, Relaxed);
        }
        if s.timers.insert(key, waker, kind) {
            self.0.changed.notify_one();
        }
        Ok(key.1)
    }

    /// Caller pins non-Unpin work at its final location. Keep one copy
    /// of the operation across suspension, even for a large plugin future.
    pub(crate) fn until<R, E: From<ScheduleError>>(
        &self,
        deadline: Option<Instant>,
        run: impl Future<Output = Result<R, E>> + Unpin,
    ) -> impl Future<Output = Result<R, E>> {
        self.until_service(deadline, None, run)
    }

    pub(crate) fn until_service<'p, R, E: From<ScheduleError>>(
        &self,
        deadline: Option<Instant>,
        pool: Option<(&'p super::ServicePool, &'p super::WaitCharge)>,
        mut run: impl Future<Output = Result<R, E>> + Unpin,
    ) -> impl Future<Output = Result<R, E>> {
        let mut budget = Budget {
            clock: self,
            end: deadline,
            pool: deadline.and(pool),
            alarm: None,
        };
        poll_fn(move |cx| {
            let mut run = std::pin::Pin::new(&mut run);
            let Some(deadline) = budget.end else {
                return run.poll(cx);
            };
            if Instant::now() >= deadline {
                budget.finish(true);
                return Poll::Ready(Err(ScheduleError::DeadlineExceeded.into()));
            }
            // Ready calls can check their deadline at both boundaries and
            // need no clock entry or timer thread. A pending call always
            // arms the deadline before returning control to its executor.
            let result = run.as_mut().poll(cx);
            let expired = Instant::now() >= deadline;
            if result.is_ready() || expired {
                // A completed future can outlive its last poll. Disarm before
                // reporting Ready, including when completion loses the tie.
                budget.finish(expired);
                if expired {
                    return Poll::Ready(Err(ScheduleError::DeadlineExceeded.into()));
                }
            } else if let Err(error) = budget.watch(deadline, cx.waker()) {
                budget.finish(false);
                return Poll::Ready(Err(error.into()));
            }
            result
        })
    }
}

impl Drop for Alarm {
    fn drop(&mut self) {
        self.clock.0.cancel(&self.key);
    }
}

impl Timers {
    fn cancel(&self, key: &Key) {
        if self.tick(key.0) < self.drained_before.load(Relaxed) {
            return;
        }
        let mut state = self.state.lock().expect("deadline clock");
        let waker = state.timers.remove(key);
        if waker.is_some() && state.timers.is_empty() {
            self.changed.notify_one();
        }
        drop(state);
        drop(waker);
    }

    // Equal ticks, including times before the epoch and saturation, always
    // fall back to the exact (Instant, ticket) lookup when cancelling.
    fn tick(&self, at: Instant) -> u64 {
        u64::try_from(at.saturating_duration_since(self.epoch).as_nanos()).unwrap_or(u64::MAX)
    }

    fn drive(&self) {
        let mut state = self.state.lock().expect("deadline clock");
        loop {
            let now = Instant::now();
            match state.timers.first() {
                Some((due, _)) if due <= now => {
                    let mut wakes = WakeBatch::default();
                    state.timers.claim(now, &mut wakes);
                    self.drained_before.store(self.tick(now), Relaxed);
                    drop(state);
                    drop(wakes);
                    state = self.state.lock().expect("deadline clock");
                }
                Some((due, _)) => {
                    state = self
                        .changed
                        .wait_timeout(state, due - now)
                        .expect("deadline clock")
                        .0;
                }
                None => {
                    let (next, result) = self
                        .changed
                        .wait_timeout(state, Duration::from_secs(1))
                        .expect("deadline clock");
                    state = next;
                    if result.timed_out() && state.timers.is_empty() {
                        state.timers = Queue::default();
                        state.active = false;
                        return;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
#[test]
fn mixed_deadlines_follow_exact_ticket_order_after_cancellation() {
    let mut queue = Queue::default();
    let mut live = std::collections::BTreeSet::new();
    let now = Instant::now();
    // Put equal deadlines on opposite sides of the merge.
    let key = |ns, id| (now + Duration::from_nanos(ns), id);
    for (id, ns) in [2, 8, 5, 1, 1, 1, 5, 9, 8, 3].into_iter().enumerate() {
        let ticket = key(ns, id as u64);
        live.insert(ticket);
        let kind = if id % 2 == 0 {
            Kind::Budget
        } else {
            Kind::Alarm
        };
        assert_eq!(
            queue.insert(ticket, Waker::noop().clone(), kind),
            live.first() == Some(&ticket)
        );
        if id == 4 {
            for cancelled in [key(8, 1), key(1, 3), key(2, 0)] {
                assert!(live.remove(&cancelled));
                assert!(queue.remove(&cancelled).is_some());
                assert!(queue.remove(&cancelled).is_none());
            }
        }
    }
    for ticket in live {
        assert_eq!(queue.first(), Some(ticket));
        assert!(queue.remove(&ticket).is_some());
    }
    assert!(queue.is_empty());
}

#[cfg(test)]
#[test]
fn reversed_budgets_leave_the_sleep_run_free_and_overflow_in_order() {
    let now = Instant::now();
    let mut queue = Queue::default();
    let mut live = std::collections::BTreeSet::new();
    let mut add = |queue: &mut Queue, kind, ns, id| {
        let key = (now + Duration::from_nanos(ns), id);
        live.insert(key);
        assert_eq!(
            queue.insert(key, Waker::noop().clone(), kind),
            live.first() == Some(&key)
        );
        key
    };
    for n in 0..32 {
        add(&mut queue, Kind::Alarm, n + 1, n * 2);
        // Four workers may finish successive registrations in reverse order.
        let reversed = n / 4 * 4 + (3 - n % 4);
        add(&mut queue, Kind::Budget, 100 + reversed, n * 2 + 1);
    }
    assert!(queue.other.is_empty());
    // A new minimum in the tree must also notify a sleeping driver.
    add(&mut queue, Kind::Budget, 0, 64);
    // Tie the last alarm across the tree and the run. Cancelling one
    // of three equal-time tickets must leave the other two in order.
    let early = add(&mut queue, Kind::Budget, 32, 65);
    let other = add(&mut queue, Kind::Alarm, 32, 66);
    assert!(queue.other.contains_key(&early));
    assert!(queue.remove(&other).is_some());
    assert!(live.remove(&other));
    for ticket in live {
        assert_eq!(queue.first(), Some(ticket));
        assert!(queue.remove(&ticket).is_some());
    }
    assert!(queue.is_empty());
}

#[cfg(test)]
#[test]
fn long_deadlines_leave_room_for_ordered_sleeps_across_bursts() {
    let mut queue = Queue::default();
    let now = Instant::now();
    let long = |id| (now + Duration::from_secs(60), id);
    let short = |id| (now + Duration::from_micros(id), id);
    let arm = |queue: &mut Queue, key: Key| {
        let kind = if key.0 == long(1).0 {
            Kind::Budget
        } else {
            Kind::Alarm
        };
        queue.insert(key, Waker::noop().clone(), kind)
    };
    assert!(arm(&mut queue, long(1)));
    assert!(!arm(&mut queue, long(2)));
    assert!(!arm(&mut queue, long(3)));
    assert!(queue.remove(&long(2)).is_some());
    for start in [4, 2005] {
        // A new long timer arrives when all the short waits have drained.
        assert!(!arm(&mut queue, long(start)));
        for id in (start + 1..start + 2000).step_by(2) {
            assert_eq!(arm(&mut queue, short(id)), id == start + 1);
            assert!(!arm(&mut queue, long(id + 1)));
        }
        assert!(queue.other.is_empty());
        assert!(queue.remove(&short(start + 3)).is_some());
        for id in (start + 1..start + 2000).step_by(2) {
            if id != start + 3 {
                assert_eq!(queue.first(), Some(short(id)));
                assert!(queue.remove(&short(id)).is_some());
            }
            assert!(queue.remove(&long(id + 1)).is_some());
        }
        assert_eq!(queue.first(), Some(long(1)));
        assert!(queue.remove(&long(start)).is_some());
    }
    assert!(queue.remove(&long(1)).is_some());
    assert_eq!(queue.first(), Some(long(3)));
    assert!(queue.remove(&long(3)).is_some());
    assert!(queue.is_empty());
}

#[cfg(test)]
#[test]
fn cancellations_between_live_timers_release_wakers_and_bound_storage() {
    use std::task::Wake;
    struct Note(AtomicU64);
    impl Wake for Note {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Relaxed);
        }
    }
    let note = Arc::new(Note(AtomicU64::new(0)));
    let mut queue = Queue::default();
    let now = Instant::now();
    let key = |id| (now, id);
    for id in 0..4096 {
        assert_eq!(
            queue.insert(key(id), Waker::from(note.clone()), Kind::Budget),
            id == 0
        );
    }
    for id in 1..4095 {
        drop(queue.remove(&key(id)).unwrap());
        assert_eq!(Arc::strong_count(&note), 4097 - id as usize);
        for run in &queue.runs {
            assert!(run.holes <= run.ordered.len() - run.holes + 32);
        }
    }
    assert!(queue.runs.iter().all(|run| run.ordered.capacity() <= 1024));
    assert_eq!(queue.first(), Some(key(0)));
    assert!(queue.remove(&key(0)).is_some());
    assert_eq!(queue.first(), Some(key(4095)));
    assert!(queue.remove(&key(4095)).is_some());
    assert!(queue.is_empty());
    assert_eq!(Arc::strong_count(&note), 1);
    assert_eq!(note.0.load(Relaxed), 0, "cancellation woke a timer");
}

#[cfg(test)]
#[test]
fn an_alarm_armed_after_its_deadline_can_still_be_cancelled() {
    // Pause the driver between two batches. Cancel individual tickets
    // after a late insertion, including another for the same deadline.
    let clock = Clock::default();
    clock.0.state.lock().unwrap().active = true;
    clock.0.drained_before.store(100, Relaxed);
    let late = clock.0.epoch + Duration::from_nanos(50);
    let arm = |at| clock.arm(at, Waker::noop().clone()).unwrap();
    let future = arm(clock.0.epoch + Duration::from_nanos(101));
    let first = arm(late);
    let second = arm(late);
    let earlier = arm(clock.0.epoch);
    drop(earlier);
    std::thread::spawn(move || drop(first)).join().unwrap();
    {
        let state = clock.0.state.lock().unwrap();
        assert_eq!(state.timers.first(), Some(second.key));
        assert!(state.timers.other.is_empty());
        let alarms = &state.timers.runs[Kind::Alarm as usize];
        assert_eq!(alarms.ordered.len(), 2);
        assert_eq!(alarms.tail(), Some(future.key));
        assert!(state.timers.runs[Kind::Budget as usize].ordered.is_empty());
    }
    drop((second, future));
    assert!(clock.0.state.lock().unwrap().timers.is_empty());
}

#[cfg(test)]
#[test]
fn ready_releases_a_deadline_even_if_the_caller_retains_the_future() {
    use std::task::{Context, Wake};
    struct Check(Clock);
    impl Wake for Check {
        fn wake(self: Arc<Self>) {
            panic!("cancelled alarm must never fire");
        }
    }
    impl Drop for Check {
        fn drop(&mut self) {
            assert!(
                self.0.0.state.try_lock().is_ok(),
                "waker dropped under lock"
            );
        }
    }
    let clock = Clock::default();
    // No driver. The deadline cannot expire while inspecting the queue.
    clock.0.state.lock().unwrap().active = true;
    let end = Instant::now() + Duration::from_secs(60);
    let mut turns = [
        Poll::Pending,
        Poll::Pending,
        Poll::Ready(Ok::<_, ScheduleError>(())),
    ]
    .into_iter();
    let operation = poll_fn(move |_| turns.next().unwrap());
    let mut run = Box::pin(clock.until(Some(end), operation));
    for _ in 0..2 {
        let waker = Waker::from(Arc::new(Check(clock.clone())));
        assert!(
            run.as_mut()
                .poll(&mut Context::from_waker(&waker))
                .is_pending()
        );
        assert!(clock.0.state.lock().unwrap().timers.first().is_some());
    }
    assert_eq!(
        run.as_mut().poll(&mut Context::from_waker(Waker::noop())),
        Poll::Ready(Ok(()))
    );
    assert!(clock.0.state.lock().unwrap().timers.is_empty());
    drop(run);
}

#[cfg(test)]
#[test]
fn a_deadline_wake_can_reenter_and_cancel_another_ticket() {
    use std::{sync::mpsc, task::Wake};
    struct Reenter(Clock, mpsc::Sender<()>);
    impl Wake for Reenter {
        fn wake(self: Arc<Self>) {
            let later = Instant::now() + Duration::from_secs(60);
            let ticket = self.0.arm(later, Waker::noop().clone()).unwrap();
            drop(ticket);
            self.1.send(()).unwrap();
        }
    }
    let clock = Clock::default();
    let (tx, rx) = mpsc::channel();
    let waker = Waker::from(Arc::new(Reenter(clock.clone(), tx)));
    let ticket = clock.arm(Instant::now(), waker).unwrap();
    rx.recv_timeout(Duration::from_secs(5)).unwrap();
    drop(ticket);
    assert!(clock.0.state.lock().unwrap().timers.is_empty());
}

#[cfg(test)]
fn notification() -> (Waker, std::sync::mpsc::Receiver<()>) {
    use std::sync::mpsc;
    use std::task::Wake;

    struct Tick(mpsc::Sender<()>);
    impl Wake for Tick {
        fn wake(self: Arc<Self>) {
            self.0.send(()).unwrap();
        }
    }

    let (tx, rx) = mpsc::channel();
    (Waker::from(Arc::new(Tick(tx))), rx)
}

#[cfg(test)]
#[test]
fn a_borrowed_deadline_keeps_one_ticket_until_migration_or_drop() {
    use std::{sync::mpsc::TryRecvError, task::Context};
    let clock = Clock::default();
    // Freeze the driver. Only registrations can affect the queue.
    clock.0.state.lock().unwrap().active = true;
    let end = Instant::now() + Duration::from_secs(60);
    let pending = std::future::pending::<Result<(), ScheduleError>>();
    let mut run = Box::pin(clock.until(Some(end), pending));
    let key = || clock.0.state.lock().unwrap().timers.first().unwrap();
    let (old, stale) = notification();
    let (new, current) = notification();
    let mut poll = |waker: &Waker| run.as_mut().poll(&mut Context::from_waker(waker));
    assert!(poll(&old).is_pending());
    let first = key();
    assert_eq!(first.0, end);
    assert!(poll(&old).is_pending());
    assert_eq!(key(), first);
    assert!(poll(&new).is_pending());
    let moved = key();
    assert_eq!(moved.0, end);
    assert_ne!(moved.1, first.1);
    assert_eq!(Arc::strong_count(&clock.0), 1);
    drop((old, new));
    assert_eq!(stale.try_recv(), Err(TryRecvError::Disconnected));
    assert_eq!(current.try_recv(), Err(TryRecvError::Empty));
    drop(run);
    assert_eq!(current.try_recv(), Err(TryRecvError::Disconnected));
    assert!(clock.0.state.lock().unwrap().timers.is_empty());
}

#[cfg(test)]
#[test]
fn timer_registration_failure_never_turns_into_an_expiry_after_ready() {
    use std::task::Context;

    let clock = Clock::default();
    let pool = super::ServicePool::new(super::ServiceSchedule::default());
    let end = Instant::now() + Duration::from_millis(150);
    let (tick, fired) = notification();
    let witness = clock.arm(end, tick).unwrap();
    let first = super::WaitCharge::default();
    let moved = super::WaitCharge::default();
    let pending = || std::future::pending::<Result<(), ScheduleError>>();
    let mut new = Box::pin(clock.until_service(Some(end), Some((&pool, &first)), pending()));
    let mut armed = Box::pin(clock.until_service(Some(end), Some((&pool, &moved)), pending()));
    let (old, stale) = notification();
    assert!(
        armed
            .as_mut()
            .poll(&mut Context::from_waker(&old))
            .is_pending()
    );
    // Both first registration and migration fail while the driver stays live.
    clock.0.state.lock().unwrap().next = u64::MAX;
    // Re-polling the same task must not require a spare ticket.
    assert!(
        armed
            .as_mut()
            .poll(&mut Context::from_waker(&old.clone()))
            .is_pending()
    );
    let mut cx = Context::from_waker(Waker::noop());
    for request in [&mut new, &mut armed] {
        assert_eq!(
            request.as_mut().poll(&mut cx),
            Poll::Ready(Err(ScheduleError::ExecutorUnavailable))
        );
    }
    drop(old);
    assert_eq!(
        stale.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Disconnected)
    );
    fired.recv_timeout(Duration::from_secs(5)).unwrap();
    drop((new, armed, witness));
    assert_eq!(pool.load().expired, 0);
    assert!(clock.0.state.lock().unwrap().timers.is_empty());
}

#[cfg(test)]
#[test]
fn delayed_unlink_cannot_erase_an_already_cancelled_wait() {
    use std::task::Context;

    let clock = Clock::default();
    let pool = super::ServicePool::new(super::ServiceSchedule {
        backpressure: true,
        ..Default::default()
    });
    let busy = pool.try_enter().unwrap();
    let wait = super::WaitCharge::default();
    let end = Instant::now() + Duration::from_millis(150);
    let (tick, rx) = notification();
    let witness = clock.arm(end, tick).unwrap();
    let mut work = Box::pin(async {
        let scope = super::ChannelScope {
            name: "app",
            grant: None,
        };
        let options = super::CallOptions::default().with_deadline(end);
        let _permit = pool
            .enter(scope, "caller", options, None, &wait, || Ok(()))
            .await?;
        Ok::<(), crate::CallError>(())
    });
    let mut request = Box::pin(clock.until_service(Some(end), Some((&pool, &wait)), work.as_mut()));
    assert!(
        request
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    assert_eq!(pool.load().pending(), 1);
    // As in ServiceHandle, the clock borrows a pinned operation. Its
    // cancellation precedes dropping the queue node. Delay the latter.
    drop(request);
    assert!(Instant::now() < end);
    rx.recv_timeout(Duration::from_secs(5)).unwrap();
    drop((work, witness, busy));
    let load = pool.load();
    assert_eq!((load.running, load.pending(), load.queued_bytes), (0, 0, 0));
    assert_eq!((load.cancelled, load.expired), (1, 0));
}
