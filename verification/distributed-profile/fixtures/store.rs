//! Single-writer, process-restartable fixture. A missing/corrupt volume
//! is never read as an empty directory.
use plugin_sdk::{
    TaskScope,
    affinity::{
        Binding, BindingHandoff, BindingHandoffService, BindingKey, BindingState, BindingStore,
        BindingStoreService, HandoffResult, HandoffStep, Retirement,
    },
    prelude::*,
    routing::InstanceId,
    services::{decode, encode},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::Write,
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock},
};

#[derive(Default)]
struct Database {
    rows: BTreeMap<BindingKey, BindingState>,
    sealed: BTreeSet<InstanceId>,
}

#[derive(plugin_sdk::serde::Serialize, plugin_sdk::serde::Deserialize)]
#[serde(crate = "plugin_sdk::serde", deny_unknown_fields)]
struct VolumeData {
    records: Vec<(BindingKey, BindingState)>,
    sealed: BTreeSet<InstanceId>,
}

struct Store {
    dir: PathBuf,
    lock: File,
    database: Mutex<Option<Database>>,
}

fn io(e: std::io::Error) -> String {
    e.to_string()
}

impl Store {
    fn open(dir: PathBuf) -> Result<Self> {
        let lock = File::open(&dir).map_err(io)?;
        lock.try_lock().map_err(|e| e.to_string())?;
        let data = fs::read_to_string(dir.join("bindings")).map_err(io)?;
        let image: plugin_sdk::Value = data.parse().map_err(|_| "invalid store data")?;
        let VolumeData { records, sealed } = if image.is_array() {
            // An existing directory can be upgraded without losing tombstones.
            VolumeData {
                records: decode(image)?,
                sealed: BTreeSet::new(),
            }
        } else {
            decode(image)?
        };
        let mut rows = BTreeMap::new();
        for (key, state) in records {
            match &state {
                BindingState::Active(b) | BindingState::Ready(b) | BindingState::Draining(b)
                    if key == b.key && !b.instance.as_str().is_empty() =>
                {
                    ()
                }
                BindingState::Closed => (),
                _ => return Err("invalid binding record".into()),
            }
            if rows.insert(key, state).is_some() {
                return Err("duplicate binding".into());
            }
        }
        Ok(Self {
            dir,
            lock,
            database: Mutex::new(Some(Database { rows, sealed })),
        })
    }

    fn update<T>(&self, change: impl FnOnce(&mut Database) -> (bool, T)) -> Result<T> {
        let mut guard = self.database.lock().map_err(|_| "directory offline")?;
        let mut db = guard.take().ok_or("recovery required")?;
        let (write, result) = change(&mut db);
        if write {
            let data = if db.sealed.is_empty() {
                encode(db.rows.iter().collect::<Vec<_>>())?
            } else {
                encode(VolumeData {
                    records: db.rows.clone().into_iter().collect(),
                    sealed: db.sealed.clone(),
                })?
            }
            .to_string();
            let tmp = self.dir.join("staging");
            let mut f = File::create(&tmp).map_err(io)?;
            f.write_all(data.as_bytes()).map_err(io)?;
            f.sync_all().map_err(io)?;
            fs::rename(tmp, self.dir.join("bindings")).map_err(io)?;
            self.lock.sync_all().map_err(io)?;
        }
        *guard = Some(db);
        Ok(result)
    }
}

impl Store {
    fn lookup(&self, key: BindingKey) -> Result<BindingState> {
        self.update(|db| {
            (
                false,
                db.rows.get(&key).cloned().unwrap_or(BindingState::Vacant),
            )
        })
    }
    fn claim(&self, key: BindingKey, instance: InstanceId) -> Result<BindingState> {
        self.update(|db| {
            if let Some(active) = db.rows.get(&key) {
                return (false, active.clone());
            }
            if db.sealed.contains(&instance) {
                return (false, BindingState::Vacant);
            }
            let winner = BindingState::Active(Binding {
                key: key.clone(),
                instance,
                generation: 1.try_into().unwrap(),
            });
            db.rows.insert(key, winner.clone());
            (true, winner)
        })
    }
    fn close(&self, expected: Binding) -> Result<bool> {
        self.update(|db| {
            let ok = db.rows.get(&expected.key) == Some(&BindingState::Active(expected.clone()));
            if ok {
                db.rows.insert(expected.key, BindingState::Closed);
            }
            (ok, ok)
        })
    }

    fn advance(&self, expected: Binding, step: HandoffStep) -> Result<HandoffResult> {
        self.update(|db| {
            let sealed = matches!(&step, HandoffStep::Activate(id) if db.sealed.contains(id));
            let current = db.rows.get(&expected.key).unwrap_or(&BindingState::Vacant);
            let result = current.advance(&expected, &step, sealed);
            if let Ok(next) = &result
                && next != current
            {
                db.rows.insert(expected.key, next.clone());
                return (true, result);
            }
            (false, result)
        })
    }

    fn seal(&self, instance: InstanceId) -> Result<Retirement> {
        self.update(|db| {
            let changed = db.sealed.insert(instance.clone());
            let mut status = Retirement {
                instance,
                active: 0,
                draining: 0,
                ready: 0,
            };
            for state in db.rows.values() {
                match state {
                    BindingState::Active(b) if b.instance == status.instance => status.active += 1,
                    BindingState::Draining(b) if b.instance == status.instance => {
                        status.draining += 1
                    }
                    BindingState::Ready(b) if b.instance == status.instance => status.ready += 1,
                    _ => (),
                }
            }
            (changed, status)
        })
    }
}

// One exclusive server for the private directory network, or a file
// mounted separately on each node and locked per operation. A contended
// mount fails the request. It never invents an empty record or replays it.
#[derive(Clone)]
enum Volume {
    Owned(Arc<Store>),
    Mounted(PathBuf),
}
#[derive(Clone)]
struct Adapter {
    volume: Volume,
    tasks: Arc<TaskScope<'static>>,
}
impl Adapter {
    async fn run<T: Send + Sync + 'static>(
        &self,
        operation: impl FnOnce(&Store) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let work = self.tasks.child()?;
        let output = Arc::new(OnceLock::new());
        let destination = output.clone();
        let volume = self.volume.clone();
        work.spawn_blocking("binding-volume", 4096, move |_| {
            let reply = match volume {
                Volume::Owned(store) => operation(&store),
                Volume::Mounted(path) => Store::open(path).and_then(|store| operation(&store)),
            };
            let _ = destination.set(reply);
            Ok(())
        })?;
        work.join().await;
        Arc::into_inner(output)
            .and_then(OnceLock::into_inner)
            .ok_or("directory job did not confirm its result")?
    }
}
impl BindingStore for Adapter {
    async fn lookup(&self, key: BindingKey) -> Result<BindingState> {
        self.run(move |store| store.lookup(key)).await
    }
    async fn claim(&self, key: BindingKey, instance: InstanceId) -> Result<BindingState> {
        self.run(move |store| store.claim(key, instance)).await
    }
    async fn close(&self, expected: Binding) -> Result<bool> {
        self.run(move |store| store.close(expected)).await
    }
}

impl BindingHandoff for Adapter {
    async fn advance(&self, expected: Binding, step: HandoffStep) -> Result<HandoffResult> {
        self.run(move |store| store.advance(expected, step)).await
    }

    async fn seal(&self, instance: InstanceId) -> Result<Retirement> {
        self.run(move |store| store.seal(instance)).await
    }
}

#[plugin(name = "store", provide(BindingStoreService, BindingHandoffService))]
pub async fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    let config = ctx.config_text();
    let volume = if let Some(path) = config.strip_prefix("mount:") {
        Store::open(path.into())?;
        Volume::Mounted(path.into())
    } else {
        Volume::Owned(Arc::new(Store::open(config.into())?))
    };
    let tasks = Arc::new(ctx.task_scope()?);
    let adapter = Adapter { volume, tasks };
    ctx.provide::<BindingHandoffService>(adapter.clone())?;
    ctx.provide::<BindingStoreService>(adapter)
}
