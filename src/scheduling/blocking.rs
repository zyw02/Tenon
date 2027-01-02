//! One bounded queue for finite blocking and asynchronous jobs. Only the dispatcher
//! calls into the task quota lock. Cancellations are delivered by WakeBatch
//! after the runtime has released its locks.
mod pending;
use pending::Classified;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::task::{Wake, Waker};
use std::time::Duration;

use super::timer::Alarm;
use super::{BlockingLimits, CallOptions, Clock, Flow, Load, ScheduleError};
use crate::quota::Quota;
use crate::resource::Resources;
use crate::runtime::run_component;
use crate::task::{AsyncTask, Task, TaskTicket};

pub(crate) struct BlockingPool {
    policy: BlockingLimits,
    task_quota: Option<Arc<Quota>>,
    clock: Clock,
    state: Mutex<State>,
    ready: Condvar,
}

#[derive(Default)]
struct State {
    workers: usize,
    // Granted jobs, including those still in ready. No generation pins.
    providers: HashMap<Provider, usize>,
    // All current heads failed only the provider check. More submissions
    // from capped flows must not rescan a growing ring on every arrival.
    all_capped: bool,
    load: Load,
    waiting: pending::Pending<Job>,
    ready: VecDeque<Job>,
    async_ready: VecDeque<Job>,
    async_running: usize,
    async_queued: usize,
    async_bytes: usize,
    peak_async: usize,
    peak_blocking: usize,
    dispatching: bool,
}

type Provider = (Arc<str>, &'static str);

impl State {
    fn unqueue(&mut self, job: &Job) {
        self.all_capped = false; // A different provider or class may now be at the front.
        self.load.dequeue(job.ticket.options.bytes);
        if job.asynchronous() {
            self.async_queued -= 1;
            self.async_bytes -= job.ticket.options.bytes;
        }
    }
}

// Drop callback captures before their dependency pins, then release the ticket.
struct Job {
    task: FiniteTask,
    pins: Arc<Resources>,
    ticket: TaskTicket,
    alarm: Option<Alarm>,
    // Last on cancellation. During execution the worker takes this guard
    // out and drops it only after returning capacity to the scheduler.
    completion: Completion,
}

impl Classified for Job {
    fn asynchronous(&self) -> bool {
        matches!(self.task, FiniteTask::Async(_))
    }
}

pub(crate) enum FiniteTask {
    Blocking(Task),
    Async(AsyncTask),
}

// The last field signals completion after the lease's future, captures,
// dependency pins, execution ticket and pool reservation have all gone.
struct AsyncSlot {
    pool: Arc<BlockingPool>,
    deadline: Option<std::time::Instant>,
    completion: Completion,
}

impl Drop for AsyncSlot {
    fn drop(&mut self) {
        let mut state = self.pool.state.lock().expect("blocking queue");
        state.async_running -= 1;
        state.load.running -= 1;
        if let Completion::Receipt(signal) = &self.completion
            && signal.cancelled()
        {
            state.load.cancelled = state.load.cancelled.saturating_add(1);
        } else if self
            .deadline
            .is_some_and(|d| std::time::Instant::now() >= d)
        {
            state.load.expired = state.load.expired.saturating_add(1);
        }
        self.pool.promote(&mut state);
        drop(self.pool.flush(state));
    }
}

pub(crate) enum Tracking {
    Detached,
    Receipt,
    Group(super::scope::Member),
}

enum Completion {
    Detached,
    Receipt(Arc<super::Signal>),
    Group { _member: super::scope::Member },
}

impl Drop for Completion {
    fn drop(&mut self) {
        if let Self::Receipt(signal) = self {
            signal.finish();
        }
    }
}

impl BlockingPool {
    pub(crate) fn new(
        policy: BlockingLimits,
        clock: Clock,
        task_quota: Option<Arc<Quota>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            policy,
            task_quota,
            clock,
            state: Mutex::default(),
            ready: Condvar::new(),
        })
    }

    pub(crate) fn snapshot(&self) -> super::ExecutionResources {
        let state = self.state.lock().expect("blocking queue");
        super::ExecutionResources {
            queued_async_bytes: state.async_bytes,
            queued_blocking_bytes: state.load.queued_bytes - state.async_bytes,
            async_limit: self.policy.async_limit.map_or(0, |n| n.get()),
            blocking_limit: self.policy.workers.get(),
            blocking_workers_per_provider: self.policy.workers_per_provider,
            queue_capacity: self.policy.queue.capacity,
            queue_bytes: self.policy.queue.bytes,
            load: super::ExecutionLoad {
                total: state.load,
                active_async: state.async_running,
                queued_async: state.async_queued,
                queued_blocking: state.load.queued - state.async_queued,
                active_blocking: state.load.running - state.async_running,
                peak_async: state.peak_async,
                peak_blocking: state.peak_blocking,
                blocking_threads: state.workers,
            },
        }
    }

    pub(crate) fn submit(
        self: &Arc<Self>,
        flow: Flow,
        options: CallOptions,
        mut ticket: TaskTicket,
        pins: Arc<Resources>,
        task: FiniteTask,
        tracking: Tracking,
    ) -> Result<Option<crate::TaskReceipt>, ScheduleError> {
        if matches!(task, FiniteTask::Async(_)) && !self.async_enabled() {
            return Err(ScheduleError::Unsupported);
        }
        let options = options.bounded(self.policy.timeout);
        ticket.options = options;
        let (receipt, completion) = match tracking {
            Tracking::Detached => (None, Completion::Detached),
            Tracking::Receipt => (
                Some(ticket.track()),
                Completion::Receipt(ticket.signal.clone().expect("tracked job")),
            ),
            Tracking::Group(member) => {
                ticket.signal = Some(member.signal());
                (None, Completion::Group { _member: member })
            }
        };
        let mut job = Job {
            task,
            pins,
            completion,
            ticket,
            alarm: None,
        };
        let mut state = self.state.lock().expect("blocking queue");
        if options.expired() {
            state.load.expired = state.load.expired.saturating_add(1);
            return Err(ScheduleError::DeadlineExceeded);
        }
        if job.ticket.cancelled() {
            state.load.cancelled = state.load.cancelled.saturating_add(1);
            return Err(ScheduleError::Cancelled);
        }
        // First give already waiting groups the capacity they can use.
        self.promote(&mut state);
        let result = (|| {
            let blocking = matches!(&job.task, FiniteTask::Blocking(_));
            let free = self.free(&state, blocking) && self.provider_free(&state.providers, &job);
            // The front of each flow keeps its FIFO position even when the
            // two job kinds have different execution limits.
            if free && !state.waiting.contains(&flow) && job.ticket.try_activate() {
                if blocking {
                    self.ensure_workers(&mut state)?;
                }
                Ok(true)
            } else {
                if let Some(d) = options.deadline {
                    job.alarm = Some(self.clock.arm(d, Waker::from(self.clone()))?);
                }
                state.load.enqueue(self.policy.queue, options.bytes)?;
                if blocking
                    && state.workers == 0
                    && let Err(e) = self.ensure_workers(&mut state)
                {
                    state.load.dequeue(options.bytes);
                    return Err(e);
                }
                Ok(false)
            }
        })();
        match result {
            Ok(true) => self.grant(&mut state, job),
            Ok(false) => {
                if job.asynchronous() {
                    state.async_queued += 1;
                    state.async_bytes += options.bytes;
                }
                if state.all_capped && self.provider_free(&state.providers, &job) {
                    state.all_capped = false;
                }
                let index = state.waiting.push(flow, job);
                if let Some(receipt) = &receipt {
                    receipt.index_job(index);
                }
            }
            Err(error) => {
                drop(self.flush(state));
                return Err(error);
            }
        }
        drop(self.flush(state));
        Ok(receipt)
    }

    pub(crate) fn async_enabled(&self) -> bool {
        self.policy.async_limit.is_some()
    }

    fn free(&self, state: &State, blocking: bool) -> bool {
        crate::rules::finite_slot(
            state.load.running,
            state.async_running,
            blocking,
            self.policy.workers.get(),
            self.policy.async_limit.map_or(0, |limit| limit.get()),
        )
    }

    // Check before activating the ticket. A capped head must neither
    // spend a task permit nor prevent another flow from using a worker.
    fn provider_free(&self, providers: &HashMap<Provider, usize>, job: &Job) -> bool {
        let Some(limit) = self.policy.workers_per_provider else {
            return true;
        };
        job.asynchronous()
            || providers
                .get(&job.ticket.provider())
                .is_none_or(|&used| crate::rules::reserve(used, 1, limit.get()).is_some())
    }

    fn grant(&self, state: &mut State, job: Job) {
        state.load.acquire();
        match &job.task {
            FiniteTask::Blocking(_) => {
                if self.policy.workers_per_provider.is_some() {
                    *state.providers.entry(job.ticket.provider()).or_default() += 1;
                }
                state.peak_blocking = state
                    .peak_blocking
                    .max(state.load.running - state.async_running);
                state.ready.push_back(job);
                self.ready.notify_one();
            }
            FiniteTask::Async(_) => {
                state.async_running += 1;
                state.peak_async = state.peak_async.max(state.async_running);
                state.async_ready.push_back(job);
            }
        }
    }

    // Never call an executor under the queue lock. An executor may even
    // discard a future synchronously. Drain iteratively in that case.
    fn flush<'a>(self: &'a Arc<Self>, mut state: MutexGuard<'a, State>) -> MutexGuard<'a, State> {
        if state.dispatching || state.async_ready.is_empty() {
            return state;
        }
        state.dispatching = true;
        while let Some(job) = state.async_ready.pop_front() {
            drop(state);
            let FiniteTask::Async(task) = job.task else {
                unreachable!()
            };
            let guard = AsyncSlot {
                pool: self.clone(),
                deadline: job.ticket.options.deadline,
                completion: job.completion,
            };
            drop(job.alarm);
            job.ticket.dispatch_pinned(job.pins, task, guard);
            state = self.state.lock().expect("blocking queue");
        }
        state.dispatching = false;
        state
    }

    /// All jobs share a fixed upper bound. Idle workers exit after one second.
    fn ensure_workers(self: &Arc<Self>, state: &mut State) -> Result<(), ScheduleError> {
        if state.workers > state.load.running - state.async_running {
            return Ok(());
        }
        let pool = self.clone();
        match std::thread::Builder::new()
            .name("blocking".into())
            .spawn(move || pool.work())
        {
            Ok(_) => state.workers += 1,
            Err(_) if state.workers == 0 => return Err(ScheduleError::ExecutorUnavailable),
            Err(_) => {} // Existing workers can still drain the bounded ready set.
        }
        Ok(())
    }

    fn promote(self: &Arc<Self>, state: &mut State) {
        while state.load.queued != 0 && !state.all_capped {
            // Do not scan every waiting flow on each arrival when the only
            // spare capacity belongs to a class with no queued jobs.
            let sync_free = state.load.queued > state.async_queued && self.free(state, true);
            let async_free = state.async_queued != 0 && self.free(state, false);
            if !sync_free && !async_free {
                break;
            }
            // All flows share this upper bound. Release notifies this pool.
            // The actual acquisition remains in try_activate under the
            // scope quota lock and also accounts for non-pooled work.
            if self
                .task_quota
                .as_ref()
                .is_some_and(|q| q.in_use() == q.limit())
            {
                break;
            }
            let mut all_capped = sync_free && state.async_queued == 0;
            let Some(job) = state.waiting.pop_if([sync_free, async_free], |job| {
                if !self.provider_free(&state.providers, job) {
                    return false;
                }
                all_capped = false; // Scope or task quota may change independently.
                job.ticket.try_activate()
            }) else {
                state.all_capped = all_capped;
                break;
            };
            state.unqueue(&job);
            if matches!(job.task, FiniteTask::Blocking(_)) {
                self.ensure_workers(state)
                    .expect("the last worker stays while work is queued");
            }
            self.grant(state, job);
        }
    }

    pub(crate) fn capacity_available(self: &Arc<Self>) {
        let mut state = self.state.lock().expect("blocking queue");
        self.promote(&mut state);
        drop(self.flush(state));
    }

    /// A receipt belongs to exactly one job. A drop or delayed cancellation
    /// cannot match a later job because the original signal is still alive.
    /// Avoid compacting every queue on each single cancellation.
    pub(crate) fn cancel_one(self: &Arc<Self>, signal: &super::Signal) {
        let mut state = self.state.lock().expect("blocking queue");
        let index = signal.cell().load(Ordering::Relaxed);
        let Some(job) = state.waiting.remove_if(index, |job| {
            job.ticket
                .signal
                .as_deref()
                .is_some_and(|s| std::ptr::eq(s, signal))
        }) else {
            // A granted or running job owns its worker until actual exit.
            return;
        };
        state.load.cancelled = state.load.cancelled.saturating_add(1);
        state.unqueue(&job);
        self.promote(&mut state);
        drop(self.flush(state));
        let _ = run_component(|| {
            drop(job);
            Ok(())
        });
    }

    fn work(self: Arc<Self>) {
        let mut state = self.state.lock().expect("blocking queue");
        loop {
            if let Some(job) = state.ready.pop_front() {
                let expired = job.ticket.options.expired();
                let cancelled = job.ticket.cancelled();
                drop(state);
                let provider = self
                    .policy
                    .workers_per_provider
                    .map(|_| job.ticket.provider());
                let completion = job.completion;
                // The closure or its destructor can panic, call back into
                // the kernel or block. No dispatch lock covers this code.
                let _ = run_component(|| {
                    drop(job.alarm);
                    if !cancelled && !expired {
                        let FiniteTask::Blocking(task) = job.task else {
                            unreachable!()
                        };
                        job.ticket.run_blocking(job.pins, task);
                    } else {
                        drop(job.task);
                        drop(job.pins);
                        drop(job.ticket);
                    }
                    Ok(())
                });
                state = self.state.lock().expect("blocking queue");
                if expired {
                    state.load.expired = state.load.expired.saturating_add(1);
                } else if cancelled {
                    state.load.cancelled = state.load.cancelled.saturating_add(1);
                }
                state.load.running -= 1;
                if let Some(provider) = provider {
                    state.all_capped = false;
                    let used = state
                        .providers
                        .get_mut(&provider)
                        .expect("granted provider");
                    *used -= 1;
                    if *used == 0 {
                        state.providers.remove(&provider);
                    }
                }
                self.promote(&mut state);
                state = self.flush(state);
                if !matches!(completion, Completion::Detached) {
                    drop(state);
                    drop(completion);
                    state = self.state.lock().expect("blocking queue");
                }
                continue;
            }
            let (next, idle) = self
                .ready
                .wait_timeout(state, Duration::from_secs(1))
                .expect("blocking queue");
            state = next;
            if idle.timed_out()
                && state.ready.is_empty()
                && (state.workers > 1 || state.load.queued == state.async_queued)
            {
                state.workers -= 1;
                return;
            }
        }
    }
}

impl Wake for BlockingPool {
    fn wake(self: Arc<Self>) {
        let mut state = self.state.lock().expect("blocking queue");
        let mut waiting = std::mem::take(&mut state.waiting);
        let discarded = waiting.extract(|job| {
            if job.ticket.cancelled() {
                state.load.cancelled = state.load.cancelled.saturating_add(1);
            } else if job.ticket.options.expired() {
                state.load.expired = state.load.expired.saturating_add(1);
            } else {
                return false;
            }
            state.unqueue(job);
            true
        });
        state.waiting = waiting;
        self.promote(&mut state);
        drop(self.flush(state));
        for job in discarded {
            let _ = run_component(|| {
                drop(job);
                Ok(())
            });
        }
    }
}
