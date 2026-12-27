//! Single-writer, process-restartable fixture. A missing/corrupt volume
//! is never read as an empty directory.
use plugin_sdk::{
    TaskScope,
    affinity::{
        AffinityError, Binding, BindingHandoff, BindingHandoffService, BindingKey, BindingRecovery,
        BindingRecoveryService, BindingState, BindingStore, BindingStoreService, HandoffResult,
        HandoffStep, RecoveryRequest, RecoveryResult, Retirement,
    },
    prelude::*,
    routing::InstanceId,
    services::{decode, encode},
};
#[allow(dead_code)]
mod journal;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
};

#[derive(Default)]
struct Database {
    rows: BTreeMap<BindingKey, BindingState>,
    sealed: BTreeSet<InstanceId>,
    revision: u64,
}

#[derive(Clone, Eq, PartialEq, plugin_sdk::serde::Serialize, plugin_sdk::serde::Deserialize)]
#[serde(crate = "plugin_sdk::serde", deny_unknown_fields)]
struct Stamp {
    authority: String,
    revision: u64,
}

#[derive(plugin_sdk::serde::Serialize, plugin_sdk::serde::Deserialize)]
#[serde(crate = "plugin_sdk::serde", deny_unknown_fields)]
struct VolumeData {
    records: Vec<(BindingKey, BindingState)>,
    sealed: BTreeSet<InstanceId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stamp: Option<Stamp>,
}

#[derive(plugin_sdk::serde::Deserialize)]
#[serde(crate = "plugin_sdk::serde", deny_unknown_fields)]
struct GuardConfig {
    path: PathBuf,
    witness: PathBuf,
    journal: PathBuf,
    authority: String,
    #[serde(default)]
    mounted: bool,
}

struct Guard {
    config: Arc<GuardConfig>,
    lock: File,
}

impl Guard {
    fn open(config: Arc<GuardConfig>) -> Result<Self> {
        if config.authority.is_empty()
            || config.witness.canonicalize().map_err(io)?
                == config.path.canonicalize().map_err(io)?
        {
            return Err("an independent provisioned authority witness is required".into());
        }
        let lock = File::open(&config.witness).map_err(io)?;
        lock.try_lock().map_err(|e| e.to_string())?;
        Ok(Self { config, lock })
    }

    fn stamp(&self, revision: u64) -> Stamp {
        Stamp {
            authority: self.config.authority.clone(),
            revision,
        }
    }

    fn verify(&self, stamp: Option<&Stamp>) -> Result<u64> {
        let witness = fs::read_to_string(self.config.witness.join("stamp")).map_err(io)?;
        let witness: Stamp = decode(witness.parse().map_err(|_| "invalid authority witness")?)?;
        if stamp != Some(&witness) || witness.authority != self.config.authority {
            return Err("directory authority continuity is unconfirmed".into());
        }
        Ok(witness.revision)
    }

    // The staging image is already durable. Move the independently
    // retained witness first: an interrupted publication fails closed.
    fn advance(&self, stamp: &Stamp) -> Result<()> {
        let stage = self.config.witness.join("staging");
        write_synced(&stage, &encode(stamp)?.to_string())?;
        fs::rename(stage, self.config.witness.join("stamp")).map_err(io)?;
        self.lock.sync_all().map_err(io)?;
        Ok(())
    }
}

struct Store {
    dir: PathBuf,
    lock: File,
    witness: Option<Guard>,
    database: Mutex<Option<Database>>,
}

fn io(e: std::io::Error) -> String {
    e.to_string()
}

fn write_synced(path: &Path, data: &str) -> Result<()> {
    let mut file = File::create(path).map_err(io)?;
    file.write_all(data.as_bytes()).map_err(io)?;
    file.sync_all().map_err(io)?;
    Ok(())
}

impl Store {
    fn open(dir: PathBuf, guard: Option<Arc<GuardConfig>>) -> Result<Self> {
        let lock = File::open(&dir).map_err(io)?;
        lock.try_lock().map_err(|e| e.to_string())?;
        let witness = guard.map(Guard::open).transpose()?;
        let data = fs::read_to_string(dir.join("bindings")).map_err(io)?;
        let image: plugin_sdk::Value = data.parse().map_err(|_| "invalid store data")?;
        let VolumeData {
            records,
            sealed,
            stamp,
        } = if image.is_array() {
            // An existing directory can be upgraded without losing tombstones.
            VolumeData {
                records: decode(image)?,
                sealed: BTreeSet::new(),
                stamp: None,
            }
        } else {
            decode(image)?
        };
        let revision = match &witness {
            Some(witness) => witness.verify(stamp.as_ref())?,
            None if stamp.is_none() => 0,
            None => return Err("guarded directory needs its configured authority witness".into()),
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
            witness,
            database: Mutex::new(Some(Database {
                rows,
                sealed,
                revision,
            })),
        })
    }

    fn update<T>(&self, change: impl FnOnce(&mut Database) -> (bool, T)) -> Result<T> {
        let mut guard = self.database.lock().map_err(|_| "directory offline")?;
        let mut db = guard.take().ok_or("recovery required")?;
        if let Some(witness) = &self.witness {
            witness.verify(Some(&witness.stamp(db.revision)))?;
        }
        let (write, result) = change(&mut db);
        if write {
            let stamp = if let Some(witness) = &self.witness {
                db.revision = db
                    .revision
                    .checked_add(1)
                    .ok_or("authority revision exhausted")?;
                Some(witness.stamp(db.revision))
            } else {
                None
            };
            let data = if db.sealed.is_empty() && stamp.is_none() {
                encode(db.rows.iter().collect::<Vec<_>>())?
            } else {
                encode(VolumeData {
                    records: db.rows.clone().into_iter().collect(),
                    sealed: db.sealed.clone(),
                    stamp: stamp.clone(),
                })?
            }
            .to_string();
            let tmp = self.dir.join("staging");
            write_synced(&tmp, &data)?;
            if let Some((witness, stamp)) = self.witness.as_ref().zip(stamp.as_ref()) {
                self.lock.sync_all().map_err(io)?;
                witness.advance(stamp)?;
            }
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

    fn recover(&self, request: RecoveryRequest) -> Result<RecoveryResult> {
        let Some(witness) = &self.witness else {
            return Ok(Err(AffinityError::Unsupported));
        };
        if request.authority != witness.config.authority {
            return Ok(Err(AffinityError::Denied));
        }
        self.update(|db| {
            let state = db
                .rows
                .get(&request.expected.key)
                .unwrap_or(&BindingState::Vacant);
            let next = match state.recover(&request, db.sealed.contains(&request.destination)) {
                Ok(next) => next,
                Err(error) => return (false, Err(error)),
            };
            match journal::fence_reference(
                &witness.config.journal,
                &request.expected,
                Some(&request.destination),
            ) {
                Ok(Some(reference)) if reference == request.evidence => {
                    db.rows
                        .insert(next.key.clone(), BindingState::Active(next.clone()));
                    (true, Ok(next))
                }
                Ok(_) => (false, Err(AffinityError::Denied)),
                Err(_) => (false, Err(AffinityError::Unavailable)),
            }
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
    Mounted(PathBuf, Option<Arc<GuardConfig>>),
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
                Volume::Mounted(path, guard) => {
                    Store::open(path, guard).and_then(|store| operation(&store))
                }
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

impl BindingRecovery for Adapter {
    async fn recover(
        &self,
        _ctx: &Ctx<'_, Call>,
        request: RecoveryRequest,
    ) -> Result<RecoveryResult> {
        self.run(move |store| store.recover(request)).await
    }
}

#[plugin(
    name = "store",
    provide(BindingStoreService, BindingHandoffService, BindingRecoveryService)
)]
pub async fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    let config = ctx.config_text();
    let volume = if config.trim_start().starts_with('{') {
        let guard = Arc::new(ctx.config_as::<GuardConfig>()?);
        let store = Store::open(guard.path.clone(), Some(guard.clone()))?;
        if guard.mounted {
            drop(store);
            Volume::Mounted(guard.path.clone(), Some(guard))
        } else {
            Volume::Owned(Arc::new(store))
        }
    } else if let Some(path) = config.strip_prefix("mount:") {
        Store::open(path.into(), None)?;
        Volume::Mounted(path.into(), None)
    } else {
        Volume::Owned(Arc::new(Store::open(config.into(), None)?))
    };
    let tasks = Arc::new(ctx.task_scope()?);
    let adapter = Adapter { volume, tasks };
    ctx.provide::<BindingRecoveryService>(adapter.clone())?;
    ctx.provide::<BindingHandoffService>(adapter.clone())?;
    ctx.provide::<BindingStoreService>(adapter)
}
