//! A single-writer reference plugin for the fault tests. Only this process
//! sees the provisioned volume. No file or storage API crosses the SDK.
use plugin_sdk::{
    Result,
    affinity::{Binding, BindingKey, BindingState, BindingStore},
    routing::InstanceId,
};
use ring::digest::{SHA256, digest};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

/// Test synchronization points, driven over the private control pipe. Never
/// reached on an ordinary run. The supervisor cuts power while the single
/// writer holds the lock, so no subsequent read can observe staged data.
#[derive(Clone, Copy, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub(super) enum Cutpoint {
    Staged,
    Durable,
}

type Rows = BTreeMap<BindingKey, BindingState>;

#[derive(Clone)]
pub(super) struct Directory(Arc<Mutex<Store>>);

// A concurrent process launch can hold a duplicate of this descriptor
// until exec. Closing just the original descriptor would then leave the
// advisory lock alive past the last owner. Unlock explicitly on all paths.
struct Volume(File);

impl Drop for Volume {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

struct Store {
    root: PathBuf,
    // Lock a stable inode, never the file replaced by rename.
    volume: Volume,
    rows: Option<Rows>,
    pause: Option<Cutpoint>,
}

impl Store {
    fn checkpoint(&self, at: Cutpoint) {
        if self.pause == Some(at) {
            super::say(serde_json::json!({"paused": at}));
            loop {
                std::thread::park();
            }
        }
    }
}

impl Directory {
    pub(super) fn pause_once(&self, at: Cutpoint) -> Result<()> {
        let mut store = self.0.lock().map_err(|_| "directory unavailable")?;
        if store.pause.is_some() || store.rows.is_none() {
            return Err("cannot arm a second directory failure".into());
        }
        store.pause = Some(at);
        Ok(())
    }

    pub(super) fn open(path: &Path) -> Result<Self> {
        let volume = File::open(path)?;
        volume.try_lock()?;
        let volume = Volume(volume);
        // Provisioning is a separate step. In particular, never turn ENOENT,
        // a torn snapshot or an unsupported version into an empty directory.
        let bytes = fs::read(path.join("bindings.v1"))?;
        let (sum, body) = bytes
            .split_at_checked(32)
            .ok_or("short directory snapshot")?;
        if digest(&SHA256, body).as_ref() != sum {
            return Err("damaged directory snapshot".into());
        }
        let mut rows = Rows::new();
        for (key, state) in serde_json::from_slice::<Vec<(BindingKey, BindingState)>>(body)? {
            match &state {
                BindingState::Active(b) if b.key == key && !b.instance.as_str().is_empty() => {}
                BindingState::Closed => {}
                _ => return Err("invalid binding record".into()),
            }
            if rows.insert(key, state).is_some() {
                return Err("duplicate binding record".into());
            }
        }
        Ok(Self(Arc::new(Mutex::new(Store {
            root: path.to_owned(),
            volume,
            rows: Some(rows),
            pause: None,
        }))))
    }

    // The disk operation may finish even if the caller lost its reply.
    // Keep exclusive ownership through sync and publication in that case.
    async fn run<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut Rows) -> (T, bool) + Send + 'static,
    ) -> Result<T> {
        let store = self.0.clone();
        tokio::task::spawn_blocking(move || {
            let mut store = store.lock().map_err(|_| "directory unavailable")?;
            let mut rows = store.rows.take().ok_or("recovery required")?;
            let (result, changed) = work(&mut rows);
            if changed {
                let body = serde_json::to_vec(&rows.iter().collect::<Vec<_>>())?;
                let staging = store.root.join("pending");
                let mut output = File::create(&staging)?;
                output.write_all(digest(&SHA256, &body).as_ref())?;
                output.write_all(&body)?;
                output.sync_all()?;
                store.checkpoint(Cutpoint::Staged);
                fs::rename(staging, store.root.join("bindings.v1"))?;
                store.volume.0.sync_all()?;
                store.checkpoint(Cutpoint::Durable);
            }
            // On any I/O error above, refuse reads and writes until recovery.
            store.rows = Some(rows);
            Ok(result)
        })
        .await?
    }
}

impl BindingStore for Directory {
    async fn lookup(&self, key: BindingKey) -> Result<BindingState> {
        self.run(move |rows| {
            (
                rows.get(&key).cloned().unwrap_or(BindingState::Vacant),
                false,
            )
        })
        .await
    }

    async fn claim(&self, key: BindingKey, instance: InstanceId) -> Result<BindingState> {
        self.run(move |rows| {
            if let Some(state) = rows.get(&key) {
                return (state.clone(), false);
            }
            let state = BindingState::Active(Binding {
                key: key.clone(),
                instance,
                generation: 1.try_into().unwrap(),
            });
            rows.insert(key, state.clone());
            (state, true)
        })
        .await
    }

    async fn close(&self, expected: Binding) -> Result<bool> {
        self.run(move |rows| {
            let Some(state) = rows.get_mut(&expected.key) else {
                return (false, false);
            };
            if *state != BindingState::Active(expected) {
                return (false, false);
            }
            *state = BindingState::Closed;
            (true, true)
        })
        .await
    }
}

#[tokio::test]
async fn recovery_never_bootstraps_or_reopens_a_retired_key() -> Result<()> {
    let path = std::env::temp_dir().join(format!("directory-test-{}", std::process::id()));
    fs::create_dir(&path)?;
    let file = path.join("bindings.v1");
    assert!(Directory::open(&path).is_err());
    let snapshot = |body: &[u8]| [digest(&SHA256, body).as_ref(), body].concat();
    fs::write(&file, snapshot(b"[]"))?;
    let d = Directory::open(&path)?;
    let key = BindingKey {
        isolation: "a".into(),
        service: "s".into(),
        target: "x".into(),
        key: "book".into(),
    };
    let a = InstanceId::from_host("a".into());
    let b = InstanceId::from_host("b".into());
    let first = d.claim(key.clone(), a).await?;
    let inherited = d.0.lock().unwrap().volume.0.try_clone()?;
    let other_handle = d.clone();
    drop(d);
    assert!(Directory::open(&path).is_err());
    drop(other_handle);
    fs::write(path.join("pending"), b"partial")?;
    let d = Directory::open(&path)?;
    drop(inherited);
    assert!(Directory::open(&path).is_err());
    assert_eq!(d.claim(key.clone(), b.clone()).await?, first);
    let BindingState::Active(owner) = first else {
        panic!("expected active binding")
    };
    let mut wrong = owner.clone();
    wrong.generation = 2.try_into()?;
    assert!(!d.close(wrong).await?);
    assert!(d.close(owner).await?);
    drop(d);
    let d = Directory::open(&path)?;
    assert_eq!(d.claim(key.clone(), b.clone()).await?, BindingState::Closed);
    // Force a write failure, then confirm the in-memory candidate cannot leak.
    fs::create_dir(path.join("pending"))?;
    let new = BindingKey {
        key: "other".into(),
        ..key.clone()
    };
    assert!(d.claim(new.clone(), b).await.is_err());
    assert!(d.lookup(new.clone()).await.is_err());
    drop(d);
    let d = Directory::open(&path)?;
    assert_eq!(d.lookup(new).await?, BindingState::Vacant);
    drop(d);
    let mut damaged = fs::read(&file)?;
    damaged[0] ^= 1;
    fs::write(&file, damaged)?;
    assert!(Directory::open(&path).is_err());
    let row = (key, BindingState::Closed);
    fs::write(&file, snapshot(&serde_json::to_vec(&[&row, &row])?))?;
    assert!(Directory::open(&path).is_err());
    fs::remove_dir_all(path)?;
    Ok(())
}
