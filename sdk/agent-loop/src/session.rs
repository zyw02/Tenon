//! A local transcript belongs to one agents activation. Cloning a session
//! shares its single-writer guard, never a service handle or a borrowed ctx.
use crate::contracts::{Agents, AgentsService, Order, Turn};
use plugin_sdk::prelude::*;
use std::collections::VecDeque;
use std::sync::{
    Arc, Mutex, Weak,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

#[derive(Default)]
pub(crate) struct Factory {
    owner: Arc<()>,
    next_id: AtomicU64,
}

#[derive(Clone)]
pub struct Session(Arc<State>);

struct State {
    id: u64,
    owner: Weak<()>,
    busy: AtomicBool,
    history: Mutex<VecDeque<(Order, Turn)>>,
}

pub struct ActiveTurn {
    session: Session,
}

pub fn manifest() -> Manifest {
    crate::reentrant("agent").provide::<AgentsService>(0)
}
pub struct AgentPlugin;

impl Plugin for AgentPlugin {
    type Config = ();
    async fn apply(&self, ctx: &mut Ctx<'_, Setup>, _: &()) -> StartResult {
        ctx.provide::<AgentsService>(Factory::default())
    }
}
plugin_sdk::export_plugin!(manifest, || AgentPlugin);

impl Agents for Factory {
    fn create(&self) -> Result<Session> {
        let id = self
            .next_id
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| "session id overflow")?;
        Ok(Session(Arc::new(State {
            id,
            owner: Arc::downgrade(&self.owner),
            busy: AtomicBool::new(false),
            history: Mutex::new(VecDeque::new()),
        })))
    }

    fn enter(&self, session: Session) -> Result<ActiveTurn> {
        if !session.0.owner.ptr_eq(&Arc::downgrade(&self.owner)) {
            return Err("session belongs to another activation".into());
        }
        if session.0.busy.swap(true, Ordering::Acquire) {
            return Err("SESSION_BUSY".into());
        }
        Ok(ActiveTurn { session })
    }
}

impl Session {
    /// A diagnostic transcript, not persistent session storage.
    pub const HISTORY_LIMIT: usize = 16;
    pub fn id(&self) -> u64 {
        self.0.id
    }
    pub fn history(&self) -> Vec<(Order, Turn)> {
        self.0
            .history
            .lock()
            .expect("session history")
            .iter()
            .cloned()
            .collect()
    }
}

impl ActiveTurn {
    pub(crate) fn commit(&self, order: Order, turn: &Turn) {
        let mut history = self.session.0.history.lock().expect("session history");
        if history.len() == Session::HISTORY_LIMIT {
            history.pop_front();
        }
        history.push_back((order, turn.clone()));
    }
}

impl Drop for ActiveTurn {
    fn drop(&mut self) {
        self.session.0.busy.store(false, Ordering::Release);
    }
}
