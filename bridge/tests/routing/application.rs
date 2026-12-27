//! Test product. These plugins import the SDK only. A deployment that only
//! needs discovery and direct calls can omit the index node altogether.
use plugin_sdk::{
    prelude::*,
    routing::{InstanceId, Snapshot},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

type Name = &'static str;

// A deliberately simple application-level policy for tasks that must be
// resumed by a different ingress. First assignment wins for this test run.
// The fixture never replaces this process or promises durable recovery.
#[service(key = "index", version = "1.0", wire)]
pub trait Index {
    async fn remember(&self, key: String, choice: InstanceId) -> Result<InstanceId>;
    async fn lookup(&self, key: String) -> Result<Option<InstanceId>>;
}

#[derive(Default)]
pub struct Pins(Mutex<BTreeMap<String, InstanceId>>);

impl Index for Pins {
    async fn remember(&self, key: String, choice: InstanceId) -> Result<InstanceId> {
        Ok(self.0.lock().unwrap().entry(key).or_insert(choice).clone())
    }

    async fn lookup(&self, key: String) -> Result<Option<InstanceId>> {
        Ok(self.0.lock().unwrap().get(&key).cloned())
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Record {
    pub cursor: i64,
    source: String,
    operation: String,
    message: String,
}

#[service(key = "journal", version = "1.0", wire)]
pub trait Journal {
    async fn echo(&self, text: String) -> Result<String>;
    async fn append(
        &self,
        ctx: &Ctx<'_, Call>,
        key: String,
        operation: String,
        message: String,
    ) -> Result<Record>;
    async fn since(&self, key: String, cursor: i64) -> Result<Vec<Record>>;
}

#[derive(Default)]
pub struct Counters {
    pub received: AtomicUsize,
    pub answered: AtomicUsize,
    pub echoes: AtomicUsize,
    pub attempts: AtomicUsize,
    pub committed: AtomicUsize,
    pub delayed: tokio::sync::Notify,
    pub resume: tokio::sync::Notify,
    pub cancelled: AtomicUsize,
}

pub struct Worker {
    pub id: String,
    pub counters: Arc<Counters>,
    pub tasks: Mutex<BTreeMap<String, Vec<Record>>>,
}

impl Journal for Worker {
    async fn echo(&self, text: String) -> Result<String> {
        self.counters.echoes.fetch_add(1, Ordering::Relaxed);
        Ok(format!("{}:{text}", self.id))
    }

    async fn append(
        &self,
        ctx: &Ctx<'_, Call>,
        key: String,
        operation: String,
        message: String,
    ) -> Result<Record> {
        self.counters.attempts.fetch_add(1, Ordering::SeqCst);
        let record = {
            let mut tasks = self.tasks.lock().unwrap();
            let events = tasks.entry(key).or_default();
            if let Some(old) = events.iter().find(|r| r.operation == operation) {
                if old.message != message {
                    return Err("conflicting operation".into());
                }
                return Ok(old.clone());
            }
            let record = Record {
                cursor: 1 + events.len() as i64,
                source: self.id.clone(),
                operation,
                message,
            };
            events.push(record.clone());
            self.counters.committed.fetch_add(1, Ordering::SeqCst);
            record
        };
        // Fault injection after a visible side effect, before the reply.
        if record.operation.starts_with("hold-") {
            self.counters.delayed.notify_one();
            tokio::select! {
                _ = self.counters.resume.notified() => {}
                _ = super::wait_cancelled(ctx) => {
                    self.counters.cancelled.fetch_add(1, Ordering::SeqCst);
                }
            }
        }
        Ok(record)
    }

    async fn since(&self, key: String, cursor: i64) -> Result<Vec<Record>> {
        let tasks = self.tasks.lock().unwrap();
        let events = tasks.get(&key).ok_or("no such task")?;
        Ok(events
            .iter()
            .filter(|e| e.cursor > cursor)
            .cloned()
            .collect())
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub enum Query {
    Echo(String),
    Start(String, String, String),
    Append(String, String, String),
    Since(String, i64),
    // Operator-only observations. The public ingress has a separate allowlist.
    Pool,
    Index,
    Watch(Snapshot),
    Direct(InstanceId, String),
    Owner(String),
}

#[service(key = "session", version = "1.0")]
pub trait Session {
    async fn issue(&self, ctx: &Ctx<'_, Call>, query: Query) -> Result<Value>;
}

// One in-flight observation per activation and pool. Only concurrent
// callers join it. No completed snapshot, context or client is cached.
#[derive(Default)]
pub struct Observation(Mutex<std::sync::Weak<tokio::sync::OnceCell<Snapshot>>>);

impl Observation {
    fn join(&self) -> Arc<tokio::sync::OnceCell<Snapshot>> {
        let mut slot = self.0.lock().unwrap();
        if let Some(view) = slot.upgrade()
            && !view.initialized()
        {
            return view;
        }
        let view = Arc::new(tokio::sync::OnceCell::new());
        *slot = Arc::downgrade(&view);
        view
    }
}

pub struct Front {
    pub pool: Name,
    pub index: Name,
    pub next: AtomicUsize,
    pub least_busy: bool,
    pub waiting: Arc<AtomicUsize>,
    pub work_view: Observation,
    pub index_view: Observation,
    pub shared: Arc<AtomicUsize>,
}

impl Front {
    // Only this product opts to wait for a delayed probe. Wait before a
    // business invocation, never after an unknown operation outcome.
    async fn ready(&self, ctx: &Ctx<'_, Call>, pool: Name) -> Result<Snapshot> {
        // This is local patience, not a shorter absolute deadline to send
        // to a peer with a possibly different clock. The original call's
        // deadline and cancellation still follow ctx into every exchange.
        let observation = if pool == self.index {
            self.index_view.join()
        } else {
            self.work_view.join()
        };
        let mut leader = false;
        // An interrupted initializer gives up its place. Another caller
        // may perform discovery with its own context and remaining budget.
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            observation.get_or_try_init(|| async {
                leader = true;
                let mut view = ctx.instances(pool).await?;
                while view.unconfirmed > 0
                    && (pool == self.index || view.accepting().next().is_none())
                {
                    self.waiting.fetch_add(1, Ordering::Relaxed);
                    view = ctx.watch_instances(pool, view).await?;
                }
                Result::Ok(view)
            }),
        )
        .await
        .map_err(|_| format!("discovery {pool} deadline_exceeded"))??;
        if !leader {
            self.shared.fetch_add(1, Ordering::Relaxed);
        }
        Ok(result.clone())
    }

    async fn choose(&self, ctx: &Ctx<'_, Call>) -> Result<InstanceId> {
        let view = self.ready(ctx, self.pool).await?;
        let available: Vec<_> = view.accepting().collect();
        if available.is_empty() {
            return Err("no ready worker".into());
        }
        let choice = if self.least_busy {
            available
                .into_iter()
                .min_by_key(|c| c.queued + c.running)
                .unwrap()
        } else {
            available[self.next.fetch_add(1, Ordering::Relaxed) % available.len()]
        };
        Ok(choice.instance.clone())
    }

    // Only the application knows the meaning and lifetime of this key.
    async fn owner(&self, ctx: &Ctx<'_, Call>, key: &str, create: bool) -> Result<InstanceId> {
        let view = self.ready(ctx, self.index).await?;
        let mut candidates = view.accepting();
        let only = candidates.next().ok_or("index offline")?;
        if candidates.next().is_some() {
            return Err("ambiguous authority".into());
        }
        let index = ctx.at::<IndexService>(self.index, &only.instance)?;
        if create {
            index
                .remember(key.into(), self.choose(ctx).await?)
                .await
                .map_err(|e| format!("index remember {e}").into())
        } else {
            index
                .lookup(key.into())
                .await
                .map_err(|e| format!("index lookup {e}"))?
                .ok_or("no assignment".into())
        }
    }
}

impl Session for Front {
    async fn issue(&self, ctx: &Ctx<'_, Call>, query: Query) -> Result<Value> {
        let at = |id: &InstanceId| ctx.at::<JournalService>(self.pool, id);
        Ok(match query {
            Query::Echo(text) => json!(at(&self.choose(ctx).await?)?.echo(text).await?),
            Query::Pool => json!(ctx.instances(self.pool).await?),
            Query::Index => json!(ctx.instances(self.index).await?),
            Query::Watch(view) => json!(ctx.watch_instances(self.pool, view).await?),
            Query::Direct(id, text) => json!(at(&id)?.echo(text).await?),
            Query::Owner(key) => json!(self.owner(ctx, &key, false).await?),
            Query::Start(key, op, msg) => {
                let id = self.owner(ctx, &key, true).await?;
                json!(
                    at(&id)?
                        .append(key, op, msg)
                        .await
                        .map_err(|e| format!("journal append {e}"))?
                )
            }
            Query::Append(key, op, msg) => {
                let id = self.owner(ctx, &key, false).await?;
                json!(
                    at(&id)?
                        .append(key, op, msg)
                        .await
                        .map_err(|e| format!("journal append {e}"))?
                )
            }
            Query::Since(key, cursor) => {
                let id = self.owner(ctx, &key, false).await?;
                json!(
                    at(&id)?
                        .since(key, cursor)
                        .await
                        .map_err(|e| format!("journal since {e}"))?
                )
            }
        })
    }
}

#[tokio::test]
async fn observation_is_scoped_recoverable_and_released_after_use() {
    let pool = Observation::default();
    let first = pool.join();
    let other = pool.join();
    assert!(Arc::ptr_eq(&first, &other));
    assert!(!Arc::ptr_eq(&first, &Observation::default().join()));

    // Synchronize on actual initializer entry. Aborting the caller must
    // release the single initializer permit, even with another reader.
    let entered = Arc::new(tokio::sync::Notify::new());
    let started = entered.clone();
    let owner = tokio::spawn(async move {
        first
            .get_or_init(|| async {
                started.notify_one();
                std::future::pending().await
            })
            .await;
    });
    let limit = std::time::Duration::from_secs(2);
    tokio::time::timeout(limit, entered.notified())
        .await
        .unwrap();
    let mut waiter = Box::pin(other.get_or_init(|| async {
        Snapshot {
            revision: 7,
            candidates: vec![],
            unconfirmed: 0,
            observation: None,
        }
    }));
    tokio::select! {
        biased;
        _ = &mut waiter => panic!("two initializers ran concurrently"),
        _ = std::future::ready(()) => {}
    }
    owner.abort();
    assert!(owner.await.unwrap_err().is_cancelled());
    let view = tokio::time::timeout(limit, waiter).await.unwrap();
    assert_eq!(view.revision, 7);

    let next = pool.join();
    assert!(!Arc::ptr_eq(&next, &other));
    assert!(next.get().is_none());
    let weak = Arc::downgrade(&next);
    drop(next);
    assert!(weak.upgrade().is_none());
}
