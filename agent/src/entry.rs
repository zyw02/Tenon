use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Write};
use std::ops::Bound::{Excluded, Unbounded};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;

use aios_kernel::{CallContext, KernelBuilder, Manifest};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::control::{BoundControl, collect_controls};
use crate::delegation::{self, DelegationRuntime};
use crate::gateway_lifecycle::{self, GatewayLifecycle, GatewayLifecycleSlot};
use crate::ports::{BoundModelTransport, model_transport_subscriptions, validate_tool_bindings};
use crate::{
    AcceptedTurn, Approval, ArchivedSession, CompactionInput, CompactionOutcome, CompactionTrigger,
    ConfiguredToolPolicy, Context, ContextEngine, ContextModelRoute, ContextProjector,
    ContextReceipt, Control, ControlAddress, ControlCaller, ControlEvent, ControlInvocation,
    ControlRequest, ControlSpec, ControlTarget, DirectToolExecutor, HistoryContext, HookContext,
    Hooks, Loop, Message, Model, Policy, Result, RunStop, RustLoop, SessionArchive,
    SessionArchiveSink, SessionReset, StopSource, Tool, ToolCatalog, ToolExecutor, TurnEnd,
    TurnPorts, loop_manifest, slot,
};

mod background;
#[cfg(feature = "async-turns")]
mod cooperative;
mod gateway_reset;
mod steering;
pub(crate) use background::{BackgroundReceipt, BackgroundRequest};
pub use steering::{SteeringReceipt, SteeringStatus};

slot!(Entry, "agent.entry", AgentEntry);
slot!(SessionManager, "session.manager", Arc<Ledger>);
slot!(Coordinator, "turn.coordinator", Arc<Ledger>);

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Ticket {
    pub session: String,
    pub epoch: u64,
    pub turn: u64,
}

impl Ticket {
    fn hook_identity(&self, agent: &str) -> HookContext {
        HookContext {
            agent: agent.to_owned(),
            session: self.session.clone(),
            epoch: self.epoch,
            turn: self.turn,
            delegation: None,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", content = "detail", rename_all = "snake_case")]
pub enum TurnStatus {
    Pending,
    Completed(String),
    Failed(String),
    Cancelled,
    Interrupted,
}

#[derive(Default)]
pub struct Ledger {
    state: Mutex<LedgerState>,
    file: Option<LedgerFile>,
    inbox_changed: Condvar,
    archive_running: AtomicBool,
    archive_cursor: AtomicU64,
}

struct LedgerFile {
    directory: PathBuf,
    _lock: File,
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct LedgerState {
    sessions: BTreeMap<String, Session>,
    turns: BTreeMap<u64, Record>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    context_outbox: BTreeMap<u64, ContextDelivery>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    session_archive_outbox: BTreeMap<u64, ArchiveDelivery>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    background: BTreeMap<u64, background::BackgroundRecord>,
    #[serde(default, skip_serializing_if = "is_zero")]
    next_background: u64,
    next_turn: u64,
    #[serde(skip)]
    controls: BTreeSet<String>,
    #[serde(skip)]
    storage_fault: Option<String>,
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

fn is_false(value: &bool) -> bool {
    !value
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct Session {
    epoch: u64,
    history: Vec<Message>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model_route: Option<ContextModelRoute>,
    requests: BTreeMap<String, u64>,
    active: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workspace: Option<Workspace>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    gateway: Option<gateway_reset::GatewaySession>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    control_events: Vec<ControlEventBatch>,
    #[serde(skip)]
    context_gate: Arc<Mutex<()>>,
    #[serde(skip)]
    settlement_gate: Arc<Mutex<()>>,
}

#[derive(Clone, Serialize, Deserialize)]
struct ControlEventBatch {
    provider: String,
    address: ControlAddress,
    events: Vec<ControlEvent>,
}

#[derive(Clone, Serialize, Deserialize)]
struct ArchiveDelivery {
    consumer: String,
    snapshot: ArchivedSession,
}

#[derive(Clone, Serialize, Deserialize)]
struct ContextDelivery {
    consumer: String,
    turn: AcceptedTurn,
    #[serde(default, skip_serializing_if = "DeliveryPhase::is_commit_only")]
    phase: DeliveryPhase,
}

#[derive(Clone, Copy, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum DeliveryPhase {
    #[default]
    Commit,
    CommitThenMaintain,
    Maintain,
}

impl DeliveryPhase {
    fn is_commit_only(&self) -> bool {
        matches!(self, Self::Commit)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Workspace {
    pub initial: PathBuf,
    pub cwd: PathBuf,
}

/// Authority for the session generation of one active turn.
pub struct SessionView<'a> {
    ledger: &'a Arc<Ledger>,
    ticket: &'a Ticket,
    inbox: std::cell::RefCell<background::TurnInbox>,
    tool_deadline: std::cell::Cell<Option<std::time::Instant>>,
    steering_seen: std::cell::Cell<usize>,
    steering_reported: std::cell::Cell<usize>,
    steering_denials: std::cell::RefCell<BTreeMap<usize, String>>,
}

impl SessionView<'_> {
    pub(crate) fn last_model_route(&self) -> Result<Option<ContextModelRoute>> {
        let state = self.ledger.lock()?;
        self.active(&state)?;
        Ok(state.sessions[&self.ticket.session].model_route.clone())
    }

    fn active(&self, state: &LedgerState) -> Result<()> {
        let turn = record(state, self.ticket)?;
        if turn.status != TurnStatus::Pending || turn.cancel.load(Ordering::Acquire) {
            return Err("session operation requires an active turn".into());
        }
        Ok(())
    }

    pub fn workspace(&self) -> Result<Option<Workspace>> {
        let state = self.ledger.lock()?;
        self.active(&state)?;
        Ok(state.sessions[&self.ticket.session].workspace.clone())
    }

    pub fn set_workspace(&self, expected: Option<&Workspace>, workspace: Workspace) -> Result<()> {
        if !workspace.initial.is_absolute() || !workspace.cwd.is_absolute() {
            return Err("session workspace paths must be absolute".into());
        }
        self.ledger.update(|state| {
            self.active(state)?;
            let session = state
                .sessions
                .get_mut(&self.ticket.session)
                .expect("active session");
            if session.workspace.as_ref() != expected
                || expected.is_some_and(|prior| prior.initial != workspace.initial)
            {
                return Err("session workspace changed during the operation".into());
            }
            session.workspace = Some(workspace);
            Ok(())
        })
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Record {
    ticket: Ticket,
    input: String,
    #[serde(default, skip_serializing_if = "is_false")]
    native_gateway: bool,
    #[serde(skip)]
    cancel: Arc<AtomicBool>,
    // Ephemeral cancellation authority. Neither a durable task ID nor an
    // owner of the corresponding plugin, job or kernel.
    #[cfg(feature = "scheduling")]
    #[serde(skip)]
    job: Option<aios_kernel::TaskCancelHandle>,
    status: TurnStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    background_delivery: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    steering: Vec<steering::Input>,
    #[serde(skip)]
    steering_closed: bool,
}

impl Ledger {
    pub fn open(directory: impl AsRef<Path>) -> Result<Self> {
        let directory = directory.as_ref().to_owned();
        fs::create_dir_all(&directory)?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(directory.join("ledger.lock"))?;
        lock.try_lock()?;
        let file = LedgerFile {
            directory,
            _lock: lock,
        };
        let mut state: LedgerState = match File::open(file.directory.join("ledger-v1.json")) {
            Ok(snapshot) => serde_json::from_reader(std::io::BufReader::new(snapshot))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => LedgerState::default(),
            Err(error) => return Err(error.into()),
        };
        let mut recovered = false;
        for record in state.turns.values_mut() {
            if record.status == TurnStatus::Pending {
                // External effects may have happened. Preserve the ticket without replaying.
                record.status = TurnStatus::Interrupted;
                recovered = true;
            }
        }
        if recovered {
            for session in state.sessions.values_mut() {
                session.active = None;
            }
        }
        recovered |= state.recover_background();
        if recovered {
            file.write(&state)?;
        }
        Ok(Self {
            state: Mutex::new(state),
            file: Some(file),
            inbox_changed: Condvar::new(),
            archive_running: AtomicBool::new(false),
            archive_cursor: AtomicU64::new(0),
        })
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, LedgerState>> {
        let state = self.state.lock().expect("ledger");
        if let Some(error) = &state.storage_fault {
            return Err(format!("Agent ledger unavailable: {error}").into());
        }
        Ok(state)
    }

    fn update<T>(&self, change: impl FnOnce(&mut LedgerState) -> Result<T>) -> Result<T> {
        let mut state = self.lock()?;
        let Some(file) = &self.file else {
            return change(&mut state);
        };
        let mut candidate = state.clone();
        let result = change(&mut candidate)?;
        if let Err(error) = file.write(&candidate) {
            state.storage_fault = Some(error.to_string());
            return Err(error);
        }
        *state = candidate;
        Ok(result)
    }

    fn accept(
        self: &Arc<Self>,
        session: &str,
        key: String,
        input: String,
    ) -> Result<(Ticket, Option<Work>)> {
        self.accept_from(session, key, input, false)
    }

    fn accept_from(
        self: &Arc<Self>,
        session: &str,
        key: String,
        input: String,
        native_gateway: bool,
    ) -> Result<(Ticket, Option<Work>)> {
        if session.is_empty() || key.is_empty() {
            return Err("session and request key are required".into());
        }
        let (ticket, admission) = self.update(|state| {
            state.check_gateway_reset(session, None)?;
            if let Some(turn) = state
                .sessions
                .get(session)
                .and_then(|session| session.requests.get(&key))
                .copied()
            {
                let existing = &state.turns[&turn];
                if existing.native_gateway != native_gateway {
                    return Err("request key belongs to another entry point".into());
                }
                if existing.input != input {
                    return Err("request key reused with different input".into());
                }
                return Ok((existing.ticket.clone(), None));
            }
            let admission = state.reserve_turn(session, input, Some(key), None, native_gateway)?;
            Ok((admission.ticket.clone(), Some(admission)))
        })?;
        Ok((
            ticket,
            admission.map(|admission| admission.into_work(self.clone())),
        ))
    }

    pub fn reset(&self, session: &str) -> Result<u64> {
        self.reset_session(session, false, None)
    }

    fn reset_session(
        &self,
        session: &str,
        reserved: bool,
        gateway_reset: Option<&str>,
    ) -> Result<u64> {
        #[cfg(feature = "scheduling")]
        let mut stop = None;
        let (epoch, cancel) = self.update(|state| {
            if !reserved && state.controls.contains(session) {
                return Err("session control operation in progress".into());
            }
            state.check_gateway_reset(session, gateway_reset)?;
            let current = state.sessions.entry(session.to_owned()).or_default();
            let epoch = current
                .epoch
                .checked_add(1)
                .ok_or("session epochs exhausted")?;
            let active = current.active;
            let mut gateway = current.gateway.take();
            if gateway_reset.is_some() {
                gateway
                    .as_mut()
                    .expect("checked gateway reset")
                    .commit(epoch);
            }
            *current = Session {
                epoch,
                context_gate: current.context_gate.clone(),
                settlement_gate: current.settlement_gate.clone(),
                gateway,
                ..Session::default()
            };
            let mut cancel = state.cancel_background(session, None);
            cancel.extend(active.map(|turn| {
                let record = state.turns.get_mut(&turn).expect("active record");
                record.status = TurnStatus::Cancelled;
                #[cfg(feature = "scheduling")]
                {
                    stop = record.job.take();
                }
                record.cancel.clone()
            }));
            Ok((epoch, cancel))
        })?;
        for cancel in cancel {
            cancel.store(true, Ordering::Release);
        }
        #[cfg(feature = "scheduling")]
        if let Some(job) = stop {
            job.cancel();
        }
        Ok(epoch)
    }

    fn admit_control(&self, session: &str) -> Result<ControlPermit<'_>> {
        self.admit_control_with_reset(session, None)
    }

    fn admit_control_with_reset(
        &self,
        session: &str,
        gateway_reset: Option<&str>,
    ) -> Result<ControlPermit<'_>> {
        if session.is_empty() {
            return Err("session name must be nonempty".into());
        }
        let mut state = self.lock()?;
        state.check_gateway_reset(session, gateway_reset)?;
        let current = state.sessions.get(session);
        if current.is_some_and(|session| session.active.is_some()) {
            return Err("session is busy".into());
        }
        let epoch = current.map_or(0, |session| session.epoch);
        let gate = current.map(|session| session.context_gate.clone());
        if !state.controls.insert(session.to_owned()) {
            return Err("session control operation in progress".into());
        }
        Ok(ControlPermit {
            ledger: self,
            session: session.to_owned(),
            epoch,
            gate,
            through_turn: state.next_turn,
        })
    }

    fn follow(&self, ticket: &Ticket) -> Result<TurnStatus> {
        let state = self.lock()?;
        Ok(record(&state, ticket)?.status.clone())
    }

    fn cancel(&self, ticket: &Ticket) -> Result<(bool, bool)> {
        let state = self.lock()?;
        let record = record(&state, ticket)?;
        let pending = record.status == TurnStatus::Pending;
        let mut first = false;
        if pending {
            first = !record.cancel.swap(true, Ordering::AcqRel);
            for child in state
                .background
                .values()
                .filter(|child| child.parent_matches(ticket))
            {
                child.cancel();
            }
        }
        #[cfg(feature = "scheduling")]
        if first {
            let job = record.job.clone();
            // Releasing a queued closure can synchronously settle its work.
            // Do not reenter the ledger under the state lock.
            drop(state);
            if let Some(job) = job {
                job.cancel();
            }
        }
        Ok((pending, first))
    }

    fn claim_archive(self: &Arc<Self>, agent: &str, consumer: &str) -> Result<Option<ArchiveWork>> {
        let state = self.lock()?;
        let cursor = self.archive_cursor.load(Ordering::Acquire);
        let outbox = &state.session_archive_outbox;
        let delivery = outbox
            .range((Excluded(cursor), Unbounded))
            .chain(outbox.range(..=cursor))
            .map(|(_, delivery)| delivery)
            .find(|delivery| {
                delivery.snapshot.identity.agent == agent && delivery.consumer == consumer
            });
        let Some(delivery) = delivery else {
            return Ok(None);
        };
        if self.archive_running.swap(true, Ordering::AcqRel) {
            return Ok(None);
        }
        self.archive_cursor
            .store(delivery.snapshot.identity.turn, Ordering::Release);
        Ok(Some(ArchiveWork {
            ledger: self.clone(),
            delivery: delivery.clone(),
        }))
    }

    fn pending_maintenance(&self, consumer: &str) -> Result<bool> {
        Ok(self
            .lock()?
            .context_outbox
            .values()
            .any(|delivery| delivery.consumer == consumer && !delivery.phase.is_commit_only()))
    }

    fn deliver_context(
        &self,
        gate: &Mutex<()>,
        through: &HookContext,
        provider: &dyn ContextProjector,
        ctx: &CallContext<'_>,
        host: &CallContext<'_>,
    ) -> Result<()> {
        let Some(consumer) = provider.consumer() else {
            return Ok(());
        };
        let _gate = gate.lock().map_err(|_| "context delivery lock poisoned")?;
        let subscriptions = model_transport_subscriptions(host)?;
        loop {
            let next = self
                .lock()?
                .context_outbox
                .range(..=through.turn)
                .map(|(_, delivery)| delivery)
                .find(|delivery| {
                    delivery.consumer == consumer
                        && delivery.turn.identity.agent == through.agent
                        && delivery.turn.identity.session == through.session
                })
                .cloned();
            let Some(delivery) = next else {
                return Ok(());
            };
            if !delivery.phase.is_commit_only() && !provider.maintains_accepted_turns() {
                return Err(
                    "context consumer replacement lacks pending maintenance support".into(),
                );
            }
            let turn = &delivery.turn;
            let transport = BoundModelTransport {
                ctx: host,
                identity: &turn.identity,
                subscriptions,
                parent: None,
            };
            let transport_gate = transport.enabled();
            let next_phase = match delivery.phase {
                DeliveryPhase::Commit | DeliveryPhase::CommitThenMaintain => {
                    match provider.commit_with_transport_gate(ctx, turn, transport_gate)? {
                        ContextReceipt::Committed | ContextReceipt::Duplicate => {}
                    }
                    matches!(delivery.phase, DeliveryPhase::CommitThenMaintain)
                        .then_some(DeliveryPhase::Maintain)
                }
                DeliveryPhase::Maintain => {
                    provider.maintain_with_transport_gate(ctx, turn, transport_gate)?;
                    None
                }
            };
            self.update(|state| {
                if let Some(phase) = next_phase {
                    state
                        .context_outbox
                        .get_mut(&turn.identity.turn)
                        .expect("active context delivery")
                        .phase = phase;
                } else {
                    state.context_outbox.remove(&turn.identity.turn);
                }
                Ok(())
            })?;
        }
    }
}

struct ArchiveWork {
    ledger: Arc<Ledger>,
    delivery: ArchiveDelivery,
}

impl ArchiveWork {
    fn deliver(self, sink: &dyn SessionArchiveSink) -> Result<()> {
        if sink.consumer() != self.delivery.consumer {
            return Err("session archive destination changed before delivery".into());
        }
        let snapshot = &self.delivery.snapshot;
        sink.store(snapshot)?;
        self.ledger.update(|state| {
            // A newer snapshot may already have replaced this queue entry.
            state.session_archive_outbox.remove(&snapshot.identity.turn);
            Ok(())
        })
    }
}

impl Drop for ArchiveWork {
    fn drop(&mut self) {
        self.ledger.archive_running.store(false, Ordering::Release);
    }
}

impl LedgerState {
    fn archive_session(&mut self, consumer: &str, identity: &HookContext, history: &[Message]) {
        self.session_archive_outbox.retain(|_, delivery| {
            let pending = &delivery.snapshot.identity;
            delivery.consumer != consumer
                || pending.agent != identity.agent
                || pending.session != identity.session
                || pending.epoch != identity.epoch
        });
        self.session_archive_outbox.insert(
            identity.turn,
            ArchiveDelivery {
                consumer: consumer.to_owned(),
                snapshot: ArchivedSession {
                    identity: identity.clone(),
                    history: history.to_vec(),
                },
            },
        );
    }

    fn reserve_turn(
        &mut self,
        session: &str,
        input: String,
        key: Option<String>,
        background_delivery: Option<u64>,
        native_gateway: bool,
    ) -> Result<TurnAdmission> {
        if self.controls.contains(session) {
            return Err("session control operation in progress".into());
        }
        self.check_gateway_reset(session, None)?;
        let session_state = self.sessions.entry(session.to_owned()).or_default();
        if session_state.active.is_some() {
            return Err("session is busy".into());
        }
        let turn = self.next_turn.checked_add(1).ok_or("turn IDs exhausted")?;
        self.next_turn = turn;
        session_state.active = Some(turn);
        if let Some(key) = key {
            session_state.requests.insert(key, turn);
        }
        if native_gateway {
            session_state.gateway.get_or_insert_with(Default::default);
        }
        let ticket = Ticket {
            session: session.to_owned(),
            epoch: session_state.epoch,
            turn,
        };
        let mut history = session_state.history.clone();
        history.push(Message::User(input.clone()));
        let cancel = Arc::new(AtomicBool::new(false));
        self.turns.insert(
            turn,
            Record {
                ticket: ticket.clone(),
                input,
                native_gateway,
                cancel: cancel.clone(),
                #[cfg(feature = "scheduling")]
                job: None,
                status: TurnStatus::Pending,
                background_delivery,
                steering: Vec::new(),
                steering_closed: false,
            },
        );
        Ok(TurnAdmission {
            ticket,
            cancel,
            history,
            context_gate: session_state.context_gate.clone(),
            settlement_gate: session_state.settlement_gate.clone(),
        })
    }
}

struct TurnAdmission {
    ticket: Ticket,
    history: Vec<Message>,
    cancel: Arc<AtomicBool>,
    context_gate: Arc<Mutex<()>>,
    settlement_gate: Arc<Mutex<()>>,
}

impl TurnAdmission {
    fn into_work(self, ledger: Arc<Ledger>) -> Work {
        Work {
            ledger,
            ticket: self.ticket,
            history: self.history,
            cancel: self.cancel,
            context_gate: self.context_gate,
            settlement_gate: self.settlement_gate,
            delivered_in_turn: Vec::new(),
            steering_denials: BTreeMap::new(),
            model_route: None,
            finished: false,
        }
    }
}

impl LedgerFile {
    fn write(&self, state: &LedgerState) -> Result<()> {
        let candidate = self.directory.join("ledger-v1.next");
        let file = File::create(&candidate)?;
        // Coalesce JSON fragments within one snapshot. Flush explicitly so an
        // I/O failure cannot be hidden by Drop before the atomic replacement.
        let mut writer = BufWriter::new(&file);
        serde_json::to_writer(&mut writer, state)?;
        writer.flush()?;
        file.sync_all()?;
        fs::rename(candidate, self.directory.join("ledger-v1.json"))?;
        File::open(&self.directory)?.sync_all()?;
        Ok(())
    }
}

struct ControlPermit<'a> {
    ledger: &'a Ledger,
    session: String,
    epoch: u64,
    gate: Option<Arc<Mutex<()>>>,
    through_turn: u64,
}

impl ControlPermit<'_> {
    fn record_events(&self, batch: ControlEventBatch) -> Result<()> {
        self.ledger.update(|state| {
            let session = state.sessions.entry(self.session.clone()).or_default();
            if session.epoch != self.epoch {
                return Err("session epoch changed during control operation".into());
            }
            session.control_events.push(batch);
            Ok(())
        })
    }
}

impl Drop for ControlPermit<'_> {
    fn drop(&mut self) {
        self.ledger
            .state
            .lock()
            .expect("ledger")
            .controls
            .remove(&self.session);
    }
}

fn record<'a>(state: &'a LedgerState, ticket: &Ticket) -> Result<&'a Record> {
    state
        .turns
        .get(&ticket.turn)
        .filter(|record| record.ticket == *ticket)
        .ok_or_else(|| "unknown turn ticket".into())
}

struct Work {
    ledger: Arc<Ledger>,
    ticket: Ticket,
    cancel: Arc<AtomicBool>,
    history: Vec<Message>,
    context_gate: Arc<Mutex<()>>,
    settlement_gate: Arc<Mutex<()>>,
    delivered_in_turn: Vec<u64>,
    steering_denials: BTreeMap<usize, String>,
    model_route: Option<Option<ContextModelRoute>>,
    finished: bool,
}

impl Work {
    fn run(mut self, ctx: CallContext<'_>) {
        let started = Instant::now();
        let identity = self
            .ticket
            .hook_identity(ctx.scope().expect("admitted turn has a scope"));
        let observers: Vec<_> = match ctx.dependency_group::<Hooks>("hooks") {
            Ok(hooks) => hooks
                .filter(|hook| {
                    matches!(
                        hook.call(|provider, _| provider.observes_turn_end()),
                        Ok(true)
                    )
                })
                .collect(),
            Err(error) => {
                eprintln!("Unable to select turn observers: {error}");
                Vec::new()
            }
        };
        let cursor = self.history.len() - 1;
        let execution = (|| -> Result<_> {
            let archive = ctx
                .dependency_group::<SessionArchive>("session-archive")?
                .next();
            let consumer = archive
                .as_ref()
                .map(|archive| archive.call(|sink, _| sink.consumer().to_owned()))
                .transpose()?;
            let (answer, delivery) = self.execute(&ctx, &identity, !observers.is_empty())?;
            Ok((answer, delivery, archive, consumer))
        })();
        let (status, delivery, archive, consumer) = match execution {
            Ok((answer, delivery, archive, consumer)) => {
                (TurnStatus::Completed(answer), delivery, archive, consumer)
            }
            Err(error) => (TurnStatus::Failed(error.to_string()), None, None, None),
        };
        let has_delivery = delivery.is_some();
        let projected = (!observers.is_empty())
            .then(|| (self.history.clone(), self.model_route.clone().flatten()));
        // Keep committed observation order across successive admissions on this session.
        // The gate covers settlement and observer enqueue, not execution or context delivery.
        let settlement = self.settlement_gate.clone();
        let settled = (!observers.is_empty()).then(|| settlement.lock().expect("settlement gate"));
        let status = match self.finish(
            status,
            delivery,
            consumer.as_deref().map(|id| (id, &identity)),
        ) {
            Ok(Some(status)) => status,
            Ok(None) => return,
            Err(error) => {
                eprintln!("Unable to record terminal turn: {error}");
                return;
            }
        };
        if let Some((messages, model_route)) = &projected {
            let event = TurnEnd {
                identity: &identity,
                status: &status,
                messages,
                cursor,
                duration_ms: started.elapsed().as_millis().try_into().unwrap_or(u64::MAX),
                model_route: model_route.as_ref(),
            };
            for observer in observers {
                match observer.call(|provider, _| provider.after_turn_end(&event)) {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => eprintln!("Turn observer failed: {error}"),
                    Err(error) => eprintln!("Turn observer unavailable: {error}"),
                }
            }
        }
        drop(settled);
        if has_delivery
            && matches!(status, TurnStatus::Completed(_))
            && let Err(error) = self.deliver_accepted(&ctx, &identity)
        {
            eprintln!("Unable to finish accepted-turn delivery: {error}");
        }
        if matches!(status, TurnStatus::Completed(_))
            && let Some(archive) = archive
        {
            let result = archive.call(|sink, _| -> Result<()> {
                if let Some(work) = self
                    .ledger
                    .claim_archive(&identity.agent, sink.consumer())?
                {
                    work.deliver(sink)?;
                }
                Ok(())
            });
            match result {
                Ok(Ok(())) => {}
                Ok(Err(error)) => eprintln!("Unable to deliver session archive: {error}"),
                Err(error) => eprintln!("Session archive unavailable: {error}"),
            }
        }
    }

    fn execute(
        &mut self,
        ctx: &CallContext<'_>,
        identity: &HookContext,
        observe_history: bool,
    ) -> Result<(String, Option<ContextDelivery>)> {
        let engine = ctx
            .dependency_group::<ContextEngine>("context-engine")?
            .next();
        let delivery_plan = if let Some(engine) = &engine {
            engine.call(|provider, child| -> Result<Option<_>> {
                let Some(consumer) = provider.consumer() else {
                    return Ok(None);
                };
                self.ledger
                    .deliver_context(&self.context_gate, identity, provider, &child, ctx)?;
                let phase = if provider.maintains_accepted_turns() {
                    DeliveryPhase::CommitThenMaintain
                } else {
                    DeliveryPhase::Commit
                };
                Ok(Some((consumer.to_owned(), phase)))
            })??
        } else {
            None
        };
        let cursor = self.history.len() - 1;
        let answer = ctx.with_dependency::<Loop, _>(|driver, _| -> Result<String> {
            let (last, prior) = self
                .history
                .split_last()
                .ok_or("admitted turn has no user input")?;
            let Message::User(input) = last else {
                return Err("admitted turn has no user input".into());
            };
            let session = SessionView::new(&self.ledger, &self.ticket);
            let committed = prior.to_vec();
            let ports = TurnPorts::new(
                ctx,
                &self.cancel,
                identity,
                session,
                &committed,
                input.clone(),
            );
            let prepared = ports.prepare_prompt(input, &committed);
            let result = prepared.and_then(|()| {
                let answer = driver.run(&ports, &mut self.history)?;
                ports.verify_final_answer(&answer)?;
                ports.verify_history(&self.history)?;
                self.delivered_in_turn = ports
                    .session
                    .commit_inbox_projection(cursor, &mut self.history);
                self.steering_denials = ports.session.steering_denials.take();
                Ok(answer)
            });
            if result.is_err() && observe_history {
                self.history = ports.observed_history();
            }
            self.model_route = ports.observed_model_route();
            result
        })??;
        let delivery = delivery_plan.map(|(consumer, phase)| ContextDelivery {
            consumer,
            phase,
            turn: AcceptedTurn {
                identity: identity.clone(),
                cursor,
                messages: self.history[cursor..].to_vec(),
            },
        });
        Ok((answer, delivery))
    }

    fn deliver_accepted(&self, ctx: &CallContext<'_>, identity: &HookContext) -> Result<()> {
        let engine = ctx
            .dependency_group::<ContextEngine>("context-engine")?
            .next()
            .ok_or("missing context engine for accepted delivery")?;
        engine.call(|provider, child| {
            self.ledger
                .deliver_context(&self.context_gate, identity, provider, &child, ctx)
        })?
    }

    /// Read the final status after settlement, including a reset that cancelled the turn.
    fn finish(
        &mut self,
        status: TurnStatus,
        delivery: Option<ContextDelivery>,
        archive: Option<(&str, &HookContext)>,
    ) -> Result<Option<TurnStatus>> {
        if std::mem::replace(&mut self.finished, true) {
            return Ok(None);
        }
        let (terminal, cancelled) = self.ledger.update(|state| {
            let record = state.turns.get(&self.ticket.turn).expect("accepted turn");
            if record.status != TurnStatus::Pending {
                return Ok((Some(record.status.clone()), Vec::new()));
            }
            #[cfg(feature = "scheduling")]
            let status = if record
                .job
                .as_ref()
                .and_then(|j| j.deadline())
                .is_some_and(|d| Instant::now() >= d)
            {
                TurnStatus::Failed(aios_kernel::ScheduleError::DeadlineExceeded.to_string())
            } else {
                status
            };
            let status = if record.cancel.load(Ordering::Acquire) {
                TurnStatus::Cancelled
            } else if matches!(status, TurnStatus::Completed(_))
                && !record.steering.is_empty()
                && !record.steering_closed
            {
                TurnStatus::Failed("turn completed before all steering input was settled".into())
            } else {
                status
            };
            if matches!(status, TurnStatus::Completed(_)) {
                state.commit_background_delivery(&self.ticket, &self.delivered_in_turn)?;
                if let Some((consumer, identity)) = archive {
                    state.archive_session(consumer, identity, &self.history);
                }
            }
            let record = state
                .turns
                .get_mut(&self.ticket.turn)
                .expect("accepted turn");
            if matches!(status, TurnStatus::Completed(_)) {
                for (&index, reason) in &self.steering_denials {
                    record.steering[index].denial = Some(reason.clone());
                }
            }
            #[cfg(feature = "scheduling")]
            {
                record.job = None;
            }
            record.status = status.clone();
            let session = state
                .sessions
                .get_mut(&self.ticket.session)
                .expect("accepted session");
            assert_eq!(session.epoch, self.ticket.epoch);
            assert_eq!(session.active.take(), Some(self.ticket.turn));
            if matches!(status, TurnStatus::Completed(_)) {
                session.history = std::mem::take(&mut self.history);
                if let Some(route) = self.model_route.take() {
                    session.model_route = route;
                }
                if let Some(delivery) = delivery {
                    state.context_outbox.insert(self.ticket.turn, delivery);
                }
                return Ok((Some(status), Vec::new()));
            }
            Ok((
                Some(status),
                state.cancel_background(&self.ticket.session, Some(self.ticket.turn)),
            ))
        })?;
        for cancel in cancelled {
            cancel.store(true, Ordering::Release);
        }
        Ok(terminal)
    }
}

impl Drop for Work {
    fn drop(&mut self) {
        let _ = self.finish(
            TurnStatus::Failed("execution did not complete in the admitted assembly".into()),
            None,
            None,
        );
    }
}

#[cfg(not(feature = "async-turns"))]
pub struct AgentEntry;

#[cfg(feature = "async-turns")]
pub struct AgentEntry {
    cooperative: Option<Arc<crate::ports::AsyncPlan>>,
}

// Preserve the previous unit value for callers constructing a sync entry.
#[cfg(feature = "async-turns")]
#[allow(non_upper_case_globals)]
pub const AgentEntry: AgentEntry = AgentEntry { cooperative: None };

impl AgentEntry {
    fn spawn_turn(&self, ctx: &CallContext<'_>, work: Work) {
        #[cfg(feature = "scheduling")]
        if ctx.has_blocking_pool() {
            drop(self.enqueue_turn(ctx, work));
            return;
        }
        // If admission fails, Work records the accepted turn's failure on drop.
        let _ = ctx.spawn_task("agent turn", move |task| {
            task.with_services(move |ctx| work.run(ctx))?;
            Ok(())
        });
    }

    #[cfg(feature = "scheduling")]
    fn dispatch_turn(
        &self,
        ctx: &CallContext<'_>,
        bytes: usize,
        accepted: Arc<Mutex<Option<Work>>>,
    ) -> std::result::Result<aios_kernel::TaskReceipt, aios_kernel::CallError> {
        #[cfg(feature = "async-turns")]
        if let Some(plan) = &self.cooperative {
            return cooperative::enqueue(ctx, bytes, accepted, plan.clone());
        }
        ctx.spawn_blocking_tracked("agent turn", bytes, move |task| {
            let work = accepted
                .lock()
                .expect("accepted turn")
                .take()
                .expect("one dispatch");
            if !work.cancel.load(Ordering::Acquire) {
                task.with_services(move |ctx| work.run(ctx))?;
            }
            Ok(())
        })
    }

    /// Keep the original ticket and single-writer session rules. Only finite
    /// turns use the shared workers, not gateways or plugin health monitors.
    #[cfg(feature = "scheduling")]
    fn enqueue_turn(
        &self,
        ctx: &CallContext<'_>,
        mut work: Work,
    ) -> Option<aios_kernel::TaskReceipt> {
        let ledger = work.ledger.clone();
        let turn = work.ticket.turn;
        let bytes = match serde_json::to_vec(&(&work.ticket, &work.history)) {
            Ok(payload) => payload.len(),
            Err(error) => {
                let _ = work.finish(TurnStatus::Failed(error.to_string()), None, None);
                return None;
            }
        };
        // Keep ownership until the queue accepts the job so a refusal records
        // its precise cause instead of the generic abandoned-work error.
        let pending = Arc::new(Mutex::new(Some(work)));
        let result = self.dispatch_turn(ctx, bytes, pending.clone());
        if let Err(error) = result {
            let mut work = pending
                .lock()
                .expect("rejected turn")
                .take()
                .expect("not dispatched");
            let _ = work.finish(TurnStatus::Failed(error.to_string()), None, None);
            return None;
        }
        let receipt = result.ok()?;
        // A reset or cancellation may have arrived between acceptance and
        // enqueue. Never install a stale handle in an already settled record.
        let cancelled = {
            let mut state = ledger.state.lock().expect("ledger");
            let record = state.turns.get_mut(&turn).expect("accepted turn");
            if record.status == TurnStatus::Pending && !record.cancel.load(Ordering::Acquire) {
                record.job = Some(receipt.cancel_handle());
                false
            } else {
                record.status == TurnStatus::Cancelled || record.cancel.load(Ordering::Acquire)
            }
        };
        if cancelled {
            receipt.cancel();
        }
        Some(receipt)
    }

    /// The optional notification belongs to a newly dispatched task. Await it
    /// outside the entry call, then read the authoritative result with follow.
    /// A duplicate or immediately refused ticket starts no new task.
    #[cfg(feature = "scheduling")]
    pub fn submit_notified(
        &self,
        ctx: CallContext<'_>,
        session: &str,
        key: String,
        input: String,
    ) -> Result<(
        Ticket,
        Option<impl std::future::Future<Output = ()> + Send + use<>>,
    )> {
        if !ctx.has_blocking_pool() {
            return Err(aios_kernel::ScheduleError::Unsupported.into());
        }
        let (ticket, work) =
            ctx.with_dependency::<Coordinator, _>(|ledger, _| ledger.accept(session, key, input))??;
        Ok((ticket, work.and_then(|work| self.enqueue_turn(&ctx, work))))
    }

    /// A busy session can retry the submission. An accepted request returns the same ticket on retry.
    pub fn submit(
        &self,
        ctx: CallContext<'_>,
        session: &str,
        key: String,
        input: String,
    ) -> Result<Ticket> {
        let (ticket, work) =
            ctx.with_dependency::<Coordinator, _>(|ledger, _| ledger.accept(session, key, input))??;
        if let Some(work) = work {
            self.spawn_turn(&ctx, work);
        }
        Ok(ticket)
    }

    pub(crate) fn submit_from_gateway(
        &self,
        ctx: CallContext<'_>,
        session: &str,
        key: String,
        input: String,
    ) -> Result<Ticket> {
        let (ticket, work) = ctx.with_dependency::<Coordinator, _>(|ledger, _| {
            ledger.accept_from(session, key, input, true)
        })??;
        if let Some(work) = work {
            self.spawn_turn(&ctx, work);
        }
        Ok(ticket)
    }

    /// Retry pending archival work under the currently selected destination.
    pub fn retry_session_archive(&self, ctx: CallContext<'_>) -> Result<()> {
        let Some(archive) = ctx
            .dependency_group::<SessionArchive>("session-archive")?
            .next()
        else {
            return Ok(());
        };
        let agent = ctx.scope().ok_or("session archive needs an Agent scope")?;
        let work = ctx.with_dependency::<Coordinator, _>(|ledger, _| {
            archive.call(|sink, _| ledger.claim_archive(agent, sink.consumer()))
        })???;
        if let Some(work) = work {
            ctx.spawn_task("deliver session archive", move |task| {
                let result = task.with_services(move |ctx| -> Result<()> {
                    let archive = ctx
                        .dependency_group::<SessionArchive>("session-archive")?
                        .next()
                        .ok_or("session archive unavailable on retry")?;
                    archive.call(|sink, _| work.deliver(sink))?
                })?;
                if let Err(error) = result {
                    eprintln!("Unable to retry session archive: {error}");
                }
                Ok(())
            })?;
        }
        Ok(())
    }

    /// Schedule one ready background result in the current Agent assembly.
    pub fn deliver_background(&self, ctx: CallContext<'_>) -> Result<bool> {
        let work = ctx
            .with_dependency::<Coordinator, _>(|ledger, _| ledger.accept_background_delivery())??;
        if let Some(work) = work {
            self.spawn_turn(&ctx, work);
            return Ok(true);
        }
        Ok(false)
    }

    pub fn follow(&self, ctx: CallContext<'_>, ticket: &Ticket) -> Result<TurnStatus> {
        ctx.with_dependency::<Coordinator, _>(|ledger, _| ledger.follow(ticket))?
    }

    /// Enqueue input for the exact admitted turn, until it closes input at finalization.
    pub fn steer(
        &self,
        ctx: CallContext<'_>,
        ticket: &Ticket,
        key: String,
        input: String,
    ) -> Result<SteeringReceipt> {
        ctx.with_dependency::<Coordinator, _>(|ledger, _| ledger.steer(ticket, key, input))?
    }

    pub fn follow_steering(
        &self,
        ctx: CallContext<'_>,
        receipt: &SteeringReceipt,
    ) -> Result<SteeringStatus> {
        ctx.with_dependency::<Coordinator, _>(|ledger, _| ledger.follow_steering(receipt))?
    }

    pub fn cancel(&self, ctx: CallContext<'_>, ticket: &Ticket) -> Result<bool> {
        let (pending, first) =
            ctx.with_dependency::<Coordinator, _>(|ledger, _| ledger.cancel(ticket))??;
        if first {
            self.observe_stop(ctx, StopSource::Client, std::slice::from_ref(ticket));
        }
        Ok(pending)
    }

    pub(crate) fn observe_stop(
        &self,
        ctx: CallContext<'_>,
        source: StopSource,
        tickets: &[Ticket],
    ) {
        let Some(agent) = ctx.scope() else { return };
        let identities: Vec<_> = tickets
            .iter()
            .map(|ticket| ticket.hook_identity(agent))
            .collect();
        let event = RunStop {
            source,
            runs: &identities,
        };
        match ctx.dependency_group::<Hooks>("hooks") {
            Ok(hooks) => {
                for hook in hooks {
                    match hook.call(|provider, _| provider.on_run_stop(&event)) {
                        Ok(Ok(())) => {}
                        Ok(Err(error)) => eprintln!("Run stop observer failed: {error}"),
                        Err(error) => eprintln!("Run stop observer unavailable: {error}"),
                    }
                }
            }
            Err(error) => eprintln!("Unable to select run stop observers: {error}"),
        }
    }

    pub(crate) fn cancel_from_gateway(
        &self,
        ctx: CallContext<'_>,
        ticket: &Ticket,
    ) -> Result<bool> {
        let (pending, _) =
            ctx.with_dependency::<Coordinator, _>(|ledger, _| ledger.cancel(ticket))??;
        Ok(pending)
    }

    pub fn reset(&self, ctx: CallContext<'_>, session: &str) -> Result<u64> {
        self.reset_with_hooks(ctx, session, None)
    }

    fn reset_with_hooks(
        &self,
        ctx: CallContext<'_>,
        session: &str,
        gateway_reset: Option<&str>,
    ) -> Result<u64> {
        let mut hooks = Vec::new();
        for binding in ctx.dependency_group::<Hooks>("hooks")? {
            if binding.call(|provider, _| provider.observes_session_reset())? {
                hooks.push(binding);
            }
        }
        ctx.with_dependency::<SessionManager, _>(|ledger, _| {
            if hooks.is_empty() {
                return ledger.reset_session(session, false, gateway_reset);
            }
            let permit = ledger.admit_control_with_reset(session, gateway_reset)?;
            let Some(gate) = &permit.gate else {
                return ledger.reset_session(session, true, gateway_reset);
            };
            let agent = ctx.scope().ok_or("session reset needs an Agent scope")?;
            let next_epoch = permit
                .epoch
                .checked_add(1)
                .ok_or("session epochs exhausted")?;
            let history = ledger.lock()?.sessions[session].history.clone();
            let event = SessionReset {
                agent,
                session,
                epoch: permit.epoch,
                next_epoch,
                history: &history,
            };
            for engine in ctx.dependency_group::<ContextEngine>("context-engine")? {
                if hooks
                    .iter()
                    .any(|hook| hook.key().name == engine.key().name)
                {
                    let through = HookContext {
                        agent: agent.to_owned(),
                        session: session.to_owned(),
                        epoch: permit.epoch,
                        turn: permit.through_turn,
                        delegation: None,
                    };
                    engine.call(|provider, child| {
                        ledger.deliver_context(gate, &through, provider, &child, &ctx)
                    })??;
                }
            }
            for hook in &hooks {
                match hook.call(|provider, _| provider.before_session_reset(&event)) {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => eprintln!("Before-session-reset observer failed: {error}"),
                    Err(error) => eprintln!("Before-session-reset observer unavailable: {error}"),
                }
            }
            let epoch = ledger.reset_session(session, true, gateway_reset)?;
            for hook in &hooks {
                match hook.call(|provider, _| provider.after_session_reset(&event)) {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => eprintln!("Session-end observer failed: {error}"),
                    Err(error) => eprintln!("Session-end observer unavailable: {error}"),
                }
            }
            Ok(epoch)
        })?
    }

    pub fn compact(
        &self,
        ctx: CallContext<'_>,
        session: &str,
        instructions: Option<&str>,
    ) -> Result<CompactionOutcome> {
        ctx.with_dependency::<SessionManager, _>(|ledger, _| {
            let permit = ledger.admit_control(session)?;
            self.compact_with_permit(
                &ctx,
                &permit,
                None,
                CompactionTrigger::Manual { instructions },
            )
        })?
    }

    fn compact_with_permit(
        &self,
        ctx: &CallContext<'_>,
        permit: &ControlPermit<'_>,
        control: Option<&BoundControl>,
        trigger: CompactionTrigger<'_>,
    ) -> Result<CompactionOutcome> {
        let engine = ctx
            .dependency_group::<ContextEngine>("context-engine")?
            .next()
            .ok_or("context compaction is unsupported without an assembled engine")?;
        if let Some(control) = control
            && (control.key.name != engine.key().name
                || control.component != engine.call(|_, child| child.component())?)
        {
            return Err("compaction command needs its context engine selected".into());
        }
        if !engine.call(|provider, _| provider.owns_compaction())? {
            return Err("context compaction is unsupported by the selected engine".into());
        }
        let agent = ctx
            .scope()
            .ok_or("context compaction needs an Agent scope")?;
        let budget = ctx
            .with_dependency::<Model, _>(|model, _| model.prompt_token_budget())?
            .ok_or("context compaction requires the model's input token budget")?;
        let identity = HookContext {
            agent: agent.to_owned(),
            session: permit.session.clone(),
            epoch: permit.epoch,
            turn: permit.through_turn,
            delegation: None,
        };
        let transport = BoundModelTransport {
            ctx,
            identity: &identity,
            subscriptions: model_transport_subscriptions(ctx)?,
            parent: None,
        };
        let history = permit
            .ledger
            .lock()?
            .sessions
            .get(&permit.session)
            .map(|session| session.history.clone())
            .unwrap_or_default();
        engine.call(|provider, child| {
            if let Some(gate) = &permit.gate {
                permit
                    .ledger
                    .deliver_context(gate, &identity, provider, &child, ctx)?;
            } else if matches!(trigger, CompactionTrigger::Manual { .. }) {
                return Err("unknown session".into());
            }
            provider.compact(
                &child,
                &CompactionInput {
                    identity: &identity,
                    committed: &history,
                    token_budget: budget,
                    trigger,
                    transport_gate: transport.enabled(),
                },
                &|| false,
            )
        })?
    }

    pub fn controls(&self, ctx: CallContext<'_>) -> Result<Vec<ControlSpec>> {
        Ok(
            collect_controls(ctx.dependency_group::<Control>("controls")?)?
                .into_values()
                .map(|control| control.spec)
                .collect(),
        )
    }

    pub fn invoke_control(
        &self,
        ctx: CallContext<'_>,
        session: Option<&str>,
        caller: &ControlCaller<'_>,
        request: &ControlRequest,
    ) -> Result<Value> {
        let mut controls = collect_controls(ctx.dependency_group::<Control>("controls")?)?;
        let control = controls
            .remove(&request.address)
            .ok_or("unknown control operation")?;
        let BoundControl {
            ref spec,
            key,
            component,
        } = control;
        spec.admit(caller, request)?;
        let binding = ctx
            .dependency_group::<Control>("controls")?
            .find(|binding| binding.key() == key)
            .ok_or("control provider missing")?;
        let agent = ctx
            .scope()
            .ok_or("control operation needs an Agent scope")?;
        ctx.with_dependency::<SessionManager, _>(|ledger, _| -> Result<Value> {
            let permit = session
                .map(|session| ledger.admit_control(session))
                .transpose()?;
            if spec.invocation == ControlInvocation::ContextCompaction {
                let permit = permit
                    .as_ref()
                    .ok_or("compaction command requires a session")?;
                let outcome = self.compact_with_permit(
                    &ctx,
                    permit,
                    Some(&control),
                    CompactionTrigger::Command {
                        args: request.args.as_deref(),
                    },
                )?;
                return outcome
                    .command_result
                    .ok_or_else(|| "missing native compaction command result".into());
            }
            if let Some(permit) = &permit
                && let Some(gate) = &permit.gate
                && let Some(engine) = ctx
                    .dependency_group::<ContextEngine>("context-engine")?
                    .find(|engine| engine.key().name == key.name)
                && engine.call(|_, child| child.component())? == component
            {
                let through = HookContext {
                    agent: agent.to_owned(),
                    session: permit.session.clone(),
                    epoch: permit.epoch,
                    turn: permit.through_turn,
                    delegation: None,
                };
                engine.call(|provider, child| {
                    ledger.deliver_context(gate, &through, provider, &child, &ctx)
                })??;
            }
            let outcome = binding.call(|provider, _| {
                provider.invoke_recorded(
                    &ControlTarget {
                        agent,
                        session,
                        epoch: permit.as_ref().map(|permit| permit.epoch),
                    },
                    caller,
                    request,
                )
            })??;
            if !outcome.events.is_empty() {
                let permit = permit.as_ref().ok_or("control events require a session")?;
                permit.record_events(ControlEventBatch {
                    provider: key.to_string(),
                    address: request.address.clone(),
                    events: outcome.events,
                })?;
            }
            Ok(outcome.result)
        })?
    }
}

pub fn register_native(builder: &mut KernelBuilder) -> Result<()> {
    builder.register(
        Manifest::new(delegation::COMPONENT)
            .provides::<crate::Delegation>(0)
            .requires::<Model>(0),
        |ctx| {
            if !ctx.with_dependency::<Model, _>(|model, _| model.delegated_model().is_some())? {
                return Err("delegation requires a bound model with delegated inference".into());
            }
            ctx.publish::<crate::Delegation>(Box::new(DelegationRuntime::default()))
        },
    )?;
    builder.register(
        Manifest::new(gateway_lifecycle::COMPONENT).provides::<GatewayLifecycleSlot>(0),
        |ctx| ctx.publish::<GatewayLifecycleSlot>(Box::new(Arc::new(GatewayLifecycle::default()))),
    )?;
    builder.register(
        Manifest::new("agent-ledger")
            .provides::<SessionManager>(0)
            .provides::<Coordinator>(0),
        |ctx| publish_ledger(ctx, Ledger::default()),
    )?;
    builder.register_configured(
        Manifest::new("agent-durable-ledger")
            .provides::<SessionManager>(0)
            .provides::<Coordinator>(0),
        |ctx, directory: &PathBuf| {
            let ledger = Ledger::open(directory).map_err(|error| error.to_string())?;
            publish_ledger(ctx, ledger)
        },
    )?;
    builder.register(
        Manifest::new("agent-entry")
            .provides::<Entry>(0)
            .requires::<SessionManager>(0)
            .requires::<Coordinator>(0)
            .requires::<Loop>(0)
            .requires::<Context>(0)
            .requires::<Model>(0)
            .requires::<Policy>(0)
            .uses_optional::<Approval>(0)
            .requires::<ToolExecutor>(0)
            .uses_group::<ToolCatalog>("catalogs", 0)
            .uses_group::<Tool>("tools", 0)
            .uses_group::<Hooks>("hooks", 0)
            .uses_group::<ContextEngine>("context-engine", 0)
            .uses_group::<Control>("controls", 0)
            .uses_group::<SessionArchive>("session-archive", 0),
        |ctx| {
            let sessions = ctx.with_dependency::<SessionManager, _>(|ledger, _| ledger.clone())?;
            let turns = ctx.with_dependency::<Coordinator, _>(|ledger, _| ledger.clone())?;
            if !Arc::ptr_eq(&sessions, &turns) {
                return Err(
                    "session manager and turn coordinator need the same session owner".into(),
                );
            }
            let archives = ctx
                .dependency_group::<SessionArchive>("session-archive")?
                .len();
            if archives > 1 || (archives == 1 && turns.file.is_none()) {
                return Err(
                    "a session archive requires one destination and a durable ledger".into(),
                );
            }
            let mut selected_compactor = None;
            {
                let mut engines = ctx.dependency_group::<ContextEngine>("context-engine")?;
                if engines.len() > 1 {
                    return Err("an Agent can bind at most one context engine".into());
                }
                if let Some(engine) = engines.next() {
                    engine.call(|provider, _| -> Result<()> {
                        if provider.owns_compaction()
                            && ctx
                                .with_dependency::<Model, _>(|model, _| {
                                    model.prompt_token_budget()
                                })?
                                .is_none_or(|budget| budget == 0)
                        {
                            return Err(
                                "context compaction requires the model's input token budget".into(),
                            );
                        }
                        let maintains = provider.maintains_accepted_turns();
                        let Some(consumer) = provider.consumer() else {
                            if maintains {
                                return Err(
                                    "accepted-turn maintenance requires a durable context consumer"
                                        .into(),
                                );
                            }
                            return Ok(());
                        };
                        if turns.file.is_none() {
                            return Err(
                                "accepted-turn delivery requires a durable session ledger".into()
                            );
                        }
                        if !maintains && turns.pending_maintenance(consumer)? {
                            return Err(
                                "context consumer replacement lacks pending maintenance support"
                                    .into(),
                            );
                        }
                        Ok(())
                    })??;
                    let (compacts, owner) = engine
                        .call(|provider, child| (provider.owns_compaction(), child.component()))?;
                    if compacts {
                        selected_compactor = Some((engine.key().name, owner));
                    }
                }
            }
            let mut hooks = BTreeSet::new();
            for hook in ctx.dependency_group::<Hooks>("hooks")? {
                if hook.call(|provider, _| {
                    provider.transforms_model_transport() || provider.observes_model_calls()
                })? && !ctx
                    .with_dependency::<Model, _>(|model, _| model.supports_transport_gate())?
                {
                    return Err(
                        "provider request hooks require a model with a transport gate".into(),
                    );
                }
                hooks.insert(hook.key().name);
            }
            for catalog in ctx.dependency_group::<ToolCatalog>("catalogs")? {
                if catalog.call(|provider, _| provider.requires_model_context())?
                    && !hooks.contains(&catalog.key().name)
                {
                    return Err(format!(
                        "tool binding {:?} requires its model-context hook",
                        catalog.key().name
                    )
                    .into());
                }
            }
            validate_tool_bindings(ctx.dependency_group::<ToolCatalog>("catalogs")?)
                .map_err(|error| error.to_string())?;
            let controls = collect_controls(ctx.dependency_group::<Control>("controls")?)
                .map_err(|error| error.to_string())?;
            if controls.values().any(|control| {
                control.spec.invocation == ControlInvocation::ContextCompaction
                    && selected_compactor != Some((control.key.name, control.component))
            }) {
                return Err("compaction command needs its context engine selected".into());
            }
            let entry = AgentEntry {
                #[cfg(feature = "async-turns")]
                cooperative: if ctx.has_async_queue() {
                    crate::ports::cooperative_bindings(ctx)?
                } else {
                    None
                },
            };
            ctx.publish::<Entry>(Box::new(entry))
        },
    )?;
    builder.register(
        Manifest::new("agent-context").provides::<Context>(0),
        |ctx| ctx.publish::<Context>(Box::new(HistoryContext)),
    )?;
    builder.register(
        Manifest::new("agent-tool-policy").provides::<Policy>(0),
        |ctx| ctx.publish::<Policy>(Box::new(ConfiguredToolPolicy)),
    )?;
    builder.register(
        Manifest::new("agent-tool-executor").provides::<ToolExecutor>(0),
        |ctx| ctx.publish::<ToolExecutor>(Box::new(DirectToolExecutor)),
    )?;
    builder.register(loop_manifest("rust-loop", "rust"), |ctx| {
        ctx.publish_named::<Loop>("rust", Box::new(RustLoop { max_steps: 16 }))
    })?;
    Ok(())
}

fn publish_ledger(
    ctx: &mut aios_kernel::StartContext<'_>,
    ledger: Ledger,
) -> aios_kernel::StartResult {
    let ledger = Arc::new(ledger);
    ctx.publish::<SessionManager>(Box::new(ledger.clone()))?;
    ctx.publish::<Coordinator>(Box::new(ledger))
}

#[cfg(test)]
mod ledger_tests {
    use super::*;

    #[test]
    fn complete_snapshots_survive_reopen_and_a_failed_replacement() -> Result<()> {
        struct Directory(PathBuf);
        impl Drop for Directory {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let path = std::env::temp_dir().join(format!(
            "aios-ledger-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        ));
        fs::create_dir(&path)?;
        let dir = Directory(path);
        let ledger = Arc::new(Ledger::open(&dir.0)?);
        let saved = dir.0.join("ledger-v1.json");
        let pending = dir.0.join("ledger-v1.next");
        let mut tickets = Vec::new();
        for input in ["small".to_owned(), "large\n\"中\"".repeat(8192)] {
            let (ticket, work) = ledger.accept("a", input.clone(), input)?;
            work.unwrap()
                .finish(TurnStatus::Completed("ok".into()), None, None)?;
            assert_eq!(fs::read(&saved)?, serde_json::to_vec(&*ledger.lock()?)?);
            assert!(!pending.exists());
            tickets.push(ticket);
        }
        let committed = fs::read(&saved)?;
        fs::create_dir(&pending)?;
        assert!(ledger.reset("a").is_err());
        assert_eq!(fs::read(&saved)?, committed);
        drop(ledger);
        let recovered = Ledger::open(&dir.0)?;
        for ticket in tickets {
            assert_eq!(
                recovered.follow(&ticket)?,
                TurnStatus::Completed("ok".into())
            );
        }
        Ok(())
    }
}
