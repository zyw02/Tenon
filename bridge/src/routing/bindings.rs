//! Private, deployment-selected binding services for Bridge route adapters.
//! Memory is scoped to one local activation. A shared file is a loopback
//! fixture. Cross-host deployments use a transactional authority over mTLS.
#[cfg(feature = "etcd")]
mod etcd;
#[cfg(feature = "etcd")]
mod transport;
use super::{Binding, BindingState, InstanceId, Manifest, NodeBuilder, Result, host, valid};
use plugin_sdk::{
    TaskScope,
    affinity::{
        BindingHandoff, BindingHandoffService, BindingKey, BindingStore, BindingStoreService,
        HandoffResult, HandoffStep, Retirement,
    },
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, TryLockError},
    io::{ErrorKind, Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};
#[cfg(feature = "etcd")]
pub use transport::Config as EtcdConfig;

/// A Profile selects one authority. There is no fallback to process-local
/// state on timeouts, contention, restart or loss of the external store.
#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum BindingStorage {
    Memory {},
    #[cfg(feature = "etcd")]
    Etcd(EtcdConfig),
    SharedFile {
        path: PathBuf,
    },
}

impl BindingStorage {
    pub const ID: &'static str = "bridge.bindings";

    pub fn kind(&self) -> &'static str {
        match self {
            Self::Memory {} => "memory",
            #[cfg(feature = "etcd")]
            Self::Etcd(_) => "etcd",
            Self::SharedFile { .. } => "shared-file",
        }
    }

    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Memory {} => Ok(()),
            #[cfg(feature = "etcd")]
            Self::Etcd(config) => config.validate(),
            Self::SharedFile { path } if path.is_absolute() && path.file_name().is_some() => Ok(()),
            Self::SharedFile { .. } => {
                Err("expected an absolute dedicated binding volume path".into())
            }
        }
    }

    /// Add the resident component to the builder. Select Self::ID with the
    /// routing components. The services are private to the specified slot.
    pub fn register(
        &self,
        builder: &mut NodeBuilder,
        name: &'static str,
        handoff: bool,
    ) -> Result<()> {
        self.validate()?;
        if matches!(self, Self::Memory {}) {
            builder.profiles.local_only = true;
        }
        let storage = self.clone();
        let mut manifest = Manifest::new(Self::ID).provide_named::<BindingStoreService>(name, 0);
        if handoff {
            manifest = manifest.provide_named::<BindingHandoffService>(name, 0);
        }
        host::register(builder.kernel(), manifest, move |ctx| {
            let store = match &storage {
                Self::Memory {} => Store::Memory(Arc::new(Mutex::new(Table::default()))),
                _ => Store::Managed(Arc::new((storage.clone(), ctx.task_scope()?))),
            };
            if handoff {
                ctx.provide_named::<BindingHandoffService>(name, store.clone())?;
            }
            ctx.provide_named::<BindingStoreService>(name, store)
        })?;
        Ok(())
    }
}

// Bounded snapshot backend intended for modest volumes. Never truncate or
// discard old bindings, seals or tombstones to make room for a new claim.
const MAX_BYTES: usize = 16 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    records: Vec<(BindingKey, BindingState)>,
    sealed: BTreeSet<InstanceId>,
}

#[derive(Default)]
struct Table {
    rows: BTreeMap<BindingKey, BindingState>,
    sealed: BTreeSet<InstanceId>,
    dirty: bool,
}

impl Table {
    fn read(path: &Path) -> Result<Self> {
        let mut bytes = Vec::new();
        File::open(path.join("bindings"))?
            .take(MAX_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MAX_BYTES {
            return Err("binding volume too large".into());
        }
        let Snapshot { records, sealed } = if bytes.trim_ascii().starts_with(b"[") {
            Snapshot {
                records: serde_json::from_slice(&bytes)?,
                sealed: BTreeSet::new(),
            }
        } else {
            serde_json::from_slice(&bytes)?
        };
        if sealed.iter().any(|id| !valid(id.as_str())) {
            return Err("invalid sealed instance".into());
        }
        let mut rows = BTreeMap::new();
        for (key, state) in records {
            match &state {
                BindingState::Active(b) | BindingState::Draining(b) | BindingState::Ready(b)
                    if b.key == key && valid(b.instance.as_str()) => {}
                BindingState::Closed => {}
                _ => return Err("invalid stored binding".into()),
            }
            if rows.insert(key, state).is_some() {
                return Err("duplicate stored binding".into());
            }
        }
        Ok(Self {
            rows,
            sealed,
            dirty: false,
        })
    }

    fn publish(self, path: &Path, directory: &File) -> Result<()> {
        let data = serde_json::to_vec(&Snapshot {
            records: self.rows.into_iter().collect(),
            sealed: self.sealed,
        })?;
        if data.len() > MAX_BYTES {
            return Err("binding volume full".into());
        }
        let stage = path.join(".bindings.tmp");
        // A crashing writer can leave a partial stage, never a partial image.
        match fs::remove_file(&stage) {
            Err(e) if e.kind() != ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
        let mut file = File::create_new(&stage)?;
        file.write_all(&data)?;
        file.sync_all()?;
        fs::rename(stage, path.join("bindings"))?;
        directory.sync_all()?;
        Ok(())
    }

    fn lookup(&self, key: &BindingKey) -> BindingState {
        self.rows.get(key).cloned().unwrap_or(BindingState::Vacant)
    }

    fn claim(&mut self, key: BindingKey, instance: InstanceId) -> BindingState {
        if let Some(state) = self.rows.get(&key) {
            return state.clone();
        }
        if self.sealed.contains(&instance) {
            return BindingState::Vacant;
        }
        let state = BindingState::Active(Binding {
            key: key.clone(),
            instance,
            generation: std::num::NonZeroU64::MIN,
        });
        self.rows.insert(key, state.clone());
        self.dirty = true;
        state
    }

    fn close(&mut self, expected: Binding) -> bool {
        let Some(state) = self.rows.get_mut(&expected.key) else {
            return false;
        };
        if *state != BindingState::Active(expected) {
            return false;
        }
        *state = BindingState::Closed;
        self.dirty = true;
        true
    }

    fn advance(&mut self, expected: Binding, step: HandoffStep) -> HandoffResult {
        let sealed = matches!(&step, HandoffStep::Activate(id) if self.sealed.contains(id));
        let current = self.lookup(&expected.key);
        let next = current.advance(&expected, &step, sealed)?;
        if next != current {
            self.rows.insert(expected.key, next.clone());
            self.dirty = true;
        }
        Ok(next)
    }

    fn seal(&mut self, instance: InstanceId) -> Retirement {
        self.dirty |= self.sealed.insert(instance.clone());
        let mut status = Retirement {
            instance,
            active: 0,
            draining: 0,
            ready: 0,
        };
        for row in self.rows.values() {
            match row {
                BindingState::Active(b) if b.instance == status.instance => status.active += 1,
                BindingState::Draining(b) if b.instance == status.instance => status.draining += 1,
                BindingState::Ready(b) if b.instance == status.instance => status.ready += 1,
                _ => {}
            }
        }
        status
    }
}

fn transaction<T>(
    path: &Path,
    write: bool,
    cancelled: impl Fn() -> bool,
    operation: impl FnOnce(&mut Table) -> T,
) -> Result<T> {
    // Lock the stable directory inode, never the file replaced by rename.
    let directory = File::open(path)?;
    let start = Instant::now();
    loop {
        if cancelled() || start.elapsed() >= Duration::from_millis(500) {
            return Err("binding volume lock unavailable".into());
        }
        match if write {
            directory.try_lock()
        } else {
            directory.try_lock_shared()
        } {
            Ok(()) => break,
            Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(2)),
            Err(TryLockError::Error(e)) => return Err(e.into()),
        }
    }
    let mut table = Table::read(path)?;
    let result = operation(&mut table);
    if table.dirty {
        if !write || cancelled() {
            return Err("binding transaction stopped".into());
        }
        table.publish(path, &directory)?;
    }
    Ok(result)
}

#[derive(Clone)]
enum Store {
    Memory(Arc<Mutex<Table>>),
    Managed(Arc<(BindingStorage, TaskScope<'static>)>),
}

enum Access<'a> {
    Table(&'a mut Table),
    #[cfg(feature = "etcd")]
    Remote(etcd::Etcd<'a>),
}

impl Store {
    async fn run<T: Send + Sync + 'static>(
        &self,
        write: bool,
        operation: impl FnOnce(Access<'_>) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let backend = match self {
            Self::Memory(table) => {
                let mut table = table
                    .lock()
                    .map_err(|_| "memory binding store unavailable")?;
                return operation(Access::Table(&mut table));
            }
            Self::Managed(backend) => backend.clone(),
        };
        let work = backend.1.child()?;
        let output = Arc::new(OnceLock::new());
        let destination = output.clone();
        #[cfg(feature = "etcd")]
        let start = Instant::now();
        work.spawn_blocking("bridge-bindings", 4096, move |task| {
            let cancelled = || task.is_cancelled();
            let result = match &backend.0 {
                BindingStorage::Memory {} => unreachable!(),
                BindingStorage::SharedFile { path } => {
                    transaction(path, write, cancelled, |table| {
                        operation(Access::Table(table))
                    })
                    .and_then(|outcome| outcome)
                }
                #[cfg(feature = "etcd")]
                BindingStorage::Etcd(config) => {
                    let deadline = start + Duration::from_millis(config.timeout_ms);
                    etcd::Etcd::new(config, deadline, &cancelled)
                        .and_then(|remote| operation(Access::Remote(remote)))
                }
            };
            let _ = destination.set(result);
            Ok(())
        })?;
        work.join().await;
        Arc::into_inner(output)
            .and_then(OnceLock::into_inner)
            .ok_or("binding operation did not confirm its result")?
    }
}

impl BindingStore for Store {
    async fn lookup(&self, key: BindingKey) -> Result<BindingState> {
        self.run(false, move |db| match db {
            Access::Table(table) => Ok(table.lookup(&key)),
            #[cfg(feature = "etcd")]
            Access::Remote(remote) => remote.lookup(key),
        })
        .await
    }

    async fn claim(&self, key: BindingKey, instance: InstanceId) -> Result<BindingState> {
        if !valid(instance.as_str()) {
            return Err("invalid claim instance".into());
        }
        self.run(true, move |db| match db {
            Access::Table(table) => Ok(table.claim(key, instance)),
            #[cfg(feature = "etcd")]
            Access::Remote(remote) => remote.claim(key, instance),
        })
        .await
    }

    async fn close(&self, expected: Binding) -> Result<bool> {
        self.run(true, move |db| match db {
            Access::Table(table) => Ok(table.close(expected)),
            #[cfg(feature = "etcd")]
            Access::Remote(remote) => remote.close(expected),
        })
        .await
    }
}

impl BindingHandoff for Store {
    async fn advance(&self, expected: Binding, step: HandoffStep) -> Result<HandoffResult> {
        if matches!(&step, HandoffStep::Activate(id) if !valid(id.as_str())) {
            return Err("invalid handoff instance".into());
        }
        self.run(true, move |db| match db {
            Access::Table(table) => Ok(table.advance(expected, step)),
            #[cfg(feature = "etcd")]
            Access::Remote(remote) => remote.advance(expected, step),
        })
        .await
    }

    async fn seal(&self, instance: InstanceId) -> Result<Retirement> {
        if !valid(instance.as_str()) {
            return Err("invalid seal instance".into());
        }
        self.run(true, move |db| match db {
            Access::Table(table) => Ok(table.seal(instance)),
            #[cfg(feature = "etcd")]
            Access::Remote(remote) => remote.seal(instance),
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kernel::{BlockingLimits, QueueLimits};
    use plugin_sdk::{affinity::AffinityError, host::Target};
    use std::{num::NonZeroUsize, sync::Barrier};

    struct Volume(PathBuf);

    impl Volume {
        fn new() -> Result<Self> {
            let mut random = [0; 8];
            getrandom::getrandom(&mut random)?;
            let path = std::env::temp_dir()
                .join(format!("bridge-volume-{:x}", u64::from_le_bytes(random)));
            fs::create_dir(&path)?;
            fs::write(path.join("bindings"), "[]")?;
            Ok(Self(path))
        }
        fn write<T>(&self, op: impl FnOnce(&mut Table) -> T) -> Result<T> {
            transaction(&self.0, true, || false, op)
        }
        fn read(&self) -> Result<BindingState> {
            transaction(&self.0, false, || false, |db| db.lookup(&key()))
        }
    }

    impl Drop for Volume {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn key() -> BindingKey {
        BindingKey {
            isolation: "team".into(),
            service: "labels@1".into(),
            target: "local".into(),
            key: "item".into(),
        }
    }
    fn id(name: &str) -> InstanceId {
        InstanceId::from_host(name.into())
    }

    #[test]
    fn simultaneous_claims_across_independent_handles_have_one_durable_winner() -> Result<()> {
        let volume = Volume::new()?;
        let barrier = Barrier::new(8);
        let borrowed = (&barrier, &volume);
        let contenders = std::thread::scope(|scope| {
            (0..8)
                .map(|n| {
                    scope.spawn(move || {
                        let (barrier, volume) = borrowed;
                        let instance = id(&format!("candidate-{n}"));
                        barrier.wait();
                        volume.write(|db| db.claim(key(), instance))
                    })
                })
                .collect::<Vec<_>>()
                .into_iter()
                .map(|job| job.join().unwrap())
                .collect::<Result<Vec<_>>>()
        })?;
        let saved = volume.read()?;
        assert!(matches!(saved, BindingState::Active(_)));
        assert!(contenders.iter().all(|reply| reply == &saved));
        let BindingState::Active(binding) = saved else {
            unreachable!()
        };
        assert!(volume.write(|db| db.close(binding))?);
        assert_eq!(
            volume.write(|db| db.claim(key(), id("new")))?,
            BindingState::Closed
        );
        Ok(())
    }

    #[test]
    fn unreadable_or_conflicting_state_never_becomes_a_vacant_claim() -> Result<()> {
        let volume = Volume::new()?;
        let path = volume.0.join("bindings");
        fs::remove_file(&path)?;
        assert!(volume.read().is_err());
        assert!(volume.write(|db| db.claim(key(), id("new"))).is_err());
        assert!(!path.exists());
        let item = (key(), BindingState::Closed);
        let duplicates = serde_json::to_vec(&[&item, &item])?;
        for bad in [b"{".to_vec(), b"null".to_vec(), duplicates] {
            fs::write(&path, &bad)?;
            assert!(volume.write(|db| db.claim(key(), id("new"))).is_err());
            assert_eq!(fs::read(&path)?, bad);
        }
        Ok(())
    }

    #[test]
    fn cancellation_and_interrupted_publication_leave_the_previous_record() -> Result<()> {
        let volume = Volume::new()?;
        let BindingState::Active(old) = volume.write(|db| db.claim(key(), id("a")))? else {
            unreachable!()
        };
        let lock = File::open(&volume.0)?;
        lock.try_lock()?;
        let attempts = std::cell::Cell::new(0);
        let cancel = || {
            attempts.set(attempts.get() + 1);
            attempts.get() >= 2
        };
        assert!(transaction(&volume.0, true, cancel, |_| panic!("entered while held")).is_err());
        drop(lock);
        fs::write(volume.0.join(".bindings.tmp"), "{")?;
        attempts.set(0);
        assert!(transaction(&volume.0, true, cancel, |db| db.close(old.clone())).is_err());
        assert_eq!(volume.read()?, BindingState::Active(old.clone()));
        assert!(volume.write(|db| db.close(old))?);
        assert_eq!(volume.read()?, BindingState::Closed);
        Ok(())
    }

    #[test]
    fn sealing_and_handoff_commit_share_one_serialization_boundary() -> Result<()> {
        let volume = Volume::new()?;
        let BindingState::Active(old) = volume.write(|db| db.claim(key(), id("a")))? else {
            unreachable!()
        };
        assert_eq!(volume.write(|db| db.seal(id("a")))?.active, 1);
        let advance = |step| volume.write(|db| db.advance(old.clone(), step));
        advance(HandoffStep::Freeze)??;
        assert!(!volume.write(|db| db.close(old.clone()))?);
        advance(HandoffStep::Quiesce)??;
        assert_eq!(volume.write(|db| db.seal(id("a")))?.ready, 1);
        volume.write(|db| db.seal(id("b")))?;
        assert_eq!(
            advance(HandoffStep::Activate(id("b")))?,
            Err(AffinityError::Retired)
        );
        let successor = advance(HandoffStep::Activate(id("c")))??;
        assert_eq!(successor, BindingState::Active(old.successor(id("c"))?));
        assert!(!volume.write(|db| db.close(old))?);
        assert_eq!(volume.read()?, successor);
        assert_eq!(volume.write(|db| db.seal(id("a")))?.active, 0);
        let other = BindingKey {
            isolation: "other".into(),
            ..key()
        };
        assert_eq!(
            volume.write(|db| db.claim(other, id("a")))?,
            BindingState::Vacant
        );
        Ok(())
    }

    #[tokio::test]
    async fn memory_tracks_one_activation_and_cannot_become_a_network_store() -> Result<()> {
        let build = || -> Result<NodeBuilder> {
            let mut builder = NodeBuilder::new("local", "test");
            BindingStorage::Memory {}.register(&mut builder, "private", true)?;
            Ok(builder)
        };
        let target = || Target::from_ids(&[BindingStorage::ID]);
        let mut invalid = build()?;
        invalid.peer("remote");
        assert!(invalid.start(target()).await.is_err());

        let node = build()?.start(target()).await?;
        let get = || {
            node.kernel()
                .service_named::<BindingStoreService>(node.scope(), "private")
                .unwrap()
        };
        let original = get();
        let client = BindingStoreService::bind(&original);
        let saved = client.claim(key(), id("first")).await?;
        node.set_target(target()).await?;
        assert_eq!(
            BindingStoreService::bind(&get()).lookup(key()).await?,
            saved
        );
        node.set_target(Target::default()).await?;
        assert!(client.lookup(key()).await.is_err());
        node.set_target(target()).await?;
        assert_eq!(
            BindingStoreService::bind(&get()).lookup(key()).await?,
            BindingState::Vacant
        );
        Ok(())
    }

    #[tokio::test]
    async fn named_store_lives_with_bridge_and_reopens_the_same_volume() -> Result<()> {
        let volume = Volume::new()?;
        let storage = BindingStorage::SharedFile {
            path: volume.0.clone(),
        };
        let mut builder = NodeBuilder::new("local", "test");
        builder.kernel().blocking_pool(BlockingLimits::new(
            NonZeroUsize::MIN,
            QueueLimits::new(4, 16384)?,
        ));
        storage.register(&mut builder, "private", false)?;
        let target = || Target::from_ids(&[BindingStorage::ID]);
        let node = builder.start(target()).await?;
        let get = || {
            node.kernel()
                .service_named::<BindingStoreService>(node.scope(), "private")
        };
        assert!(
            node.kernel()
                .service::<BindingStoreService>(node.scope())
                .is_none()
        );
        assert!(
            node.kernel()
                .service_named::<BindingHandoffService>(node.scope(), "private")
                .is_none()
        );
        let original = get().unwrap();
        let client = BindingStoreService::bind(&original);
        let saved = client.claim(key(), id("first")).await?;
        node.set_target(Target::default()).await?;
        assert!(get().is_none());
        node.set_target(target()).await?;
        assert!(client.lookup(key()).await.is_err());
        assert_eq!(
            BindingStoreService::bind(&get().unwrap())
                .lookup(key())
                .await?,
            saved
        );
        Ok(())
    }
}
