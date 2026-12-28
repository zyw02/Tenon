//! Optional, private Bridge bindings. A shared-file volume requires coherent
//! cross-host advisory locks, atomic rename and durable file/directory sync.
//! Provision a dedicated trusted directory containing "bindings" set to []
//! before first use. Never bootstrap on lookup or roll back a live volume.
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
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

/// Storage for a single routing deployment. All participating nodes must
/// reference the same physical volume. No external worker or replica cache.
#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum BindingStorage {
    SharedFile { path: PathBuf },
}

impl BindingStorage {
    pub const ID: &'static str = "bridge.bindings";

    pub fn kind(&self) -> &'static str {
        match self {
            Self::SharedFile { .. } => "shared-file",
        }
    }

    pub fn validate(&self) -> Result<()> {
        let Self::SharedFile { path } = self;
        if !path.is_absolute() || path.file_name().is_none() {
            return Err("expected an absolute dedicated binding volume path".into());
        }
        Ok(())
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
        let Self::SharedFile { path } = self.clone();
        let mut manifest = Manifest::new(Self::ID).provide_named::<BindingStoreService>(name, 0);
        if handoff {
            manifest = manifest.provide_named::<BindingHandoffService>(name, 0);
        }
        host::register(builder.kernel(), manifest, move |ctx| {
            let store = SharedFile {
                path: path.clone(),
                tasks: Arc::new(ctx.task_scope()?),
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
struct SharedFile {
    path: PathBuf,
    tasks: Arc<TaskScope<'static>>,
}

impl SharedFile {
    async fn run<T: Send + Sync + 'static>(
        &self,
        write: bool,
        operation: impl FnOnce(&mut Table) -> T + Send + 'static,
    ) -> Result<T> {
        let work = self.tasks.child()?;
        let output = Arc::new(OnceLock::new());
        let destination = output.clone();
        let path = self.path.clone();
        work.spawn_blocking("bridge-bindings", 4096, move |task| {
            let result = transaction(&path, write, || task.is_cancelled(), operation);
            let _ = destination.set(result);
            Ok(())
        })?;
        work.join().await;
        Arc::into_inner(output)
            .and_then(OnceLock::into_inner)
            .ok_or("binding operation did not confirm its result")?
    }
}

impl BindingStore for SharedFile {
    async fn lookup(&self, key: BindingKey) -> Result<BindingState> {
        self.run(false, move |db| db.lookup(&key)).await
    }

    async fn claim(&self, key: BindingKey, instance: InstanceId) -> Result<BindingState> {
        if !valid(instance.as_str()) {
            return Err("invalid claim instance".into());
        }
        self.run(true, move |db| db.claim(key, instance)).await
    }

    async fn close(&self, expected: Binding) -> Result<bool> {
        self.run(true, move |db| db.close(expected)).await
    }
}

impl BindingHandoff for SharedFile {
    async fn advance(&self, expected: Binding, step: HandoffStep) -> Result<HandoffResult> {
        if matches!(&step, HandoffStep::Activate(id) if !valid(id.as_str())) {
            return Err("invalid handoff instance".into());
        }
        self.run(true, move |db| db.advance(expected, step)).await
    }

    async fn seal(&self, instance: InstanceId) -> Result<Retirement> {
        if !valid(instance.as_str()) {
            return Err("invalid seal instance".into());
        }
        self.run(true, move |db| db.seal(instance)).await
    }
}
