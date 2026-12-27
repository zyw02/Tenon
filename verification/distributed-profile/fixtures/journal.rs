//! Example application policy, deliberately outside the directory. The
//! editor uses a durable operation log and a generation fence on the same
//! business write. No bridge component has a path to this volume.
use plugin_sdk::{
    Result,
    affinity::Binding,
    serde::{Deserialize, Serialize},
    services::{decode, encode},
};
use std::{
    fs::{self, File},
    io::Write,
    path::Path,
    time::{Duration, Instant},
};

#[derive(Serialize, Deserialize)]
#[serde(crate = "plugin_sdk::serde")]
pub struct Record {
    pub binding: Binding,
    pub generation: u64,
    pub value: u64,
    pub writer: Option<String>,
    pub subject: String,
}

// The fixture provisions this file explicitly. Missing or truncated state
// never authorizes recreating a document from an empty cache.
fn transact(
    root: &Path,
    binding: &Binding,
    write: bool,
    change: impl FnOnce(Option<&Record>) -> Result<Option<Record>>,
) -> Result<u64> {
    let io = |e: std::io::Error| e.to_string();
    let lock = File::open(root).map_err(io)?;
    if write {
        lock.try_lock().map_err(|e| e.to_string())?;
    } else {
        lock.try_lock_shared().map_err(|e| e.to_string())?;
    }
    let log = root.join("edits");
    let data = fs::read_to_string(&log).map_err(io)?;
    let mut rows: Vec<Record> = decode(data.parse().map_err(|_| "invalid application volume")?)?;
    let last = rows.iter().rev().find(|r| r.binding.key == binding.key);
    if let Some(next) = change(last)? {
        assert!(write);
        let value = next.value;
        rows.push(next);
        let stage = root.join("staging");
        let mut f = File::create(&stage).map_err(io)?;
        f.write_all(encode(rows)?.to_string().as_bytes())
            .map_err(io)?;
        f.sync_all().map_err(io)?;
        fs::rename(stage, log).map_err(io)?;
        lock.sync_all().map_err(io)?;
        Ok(value)
    } else {
        last.map(|r| r.value)
            .ok_or("missing application state".into())
    }
}

pub fn edit(
    root: &Path,
    binding: &Binding,
    node: &str,
    subject: &str,
    create: bool,
) -> Result<u64> {
    transact(root, binding, true, |last| {
        let prior = match last {
            None if create && binding.generation.get() == 1 => 0,
            Some(r)
                if !create
                    && r.generation == binding.generation.get()
                    && (r.writer.is_none() || &r.binding == binding) =>
            {
                r.value
            }
            _ => return Err("stale or missing document".into()),
        };
        Ok(Some(Record {
            generation: binding.generation.get(),
            value: prior.checked_add(1).ok_or("value exhausted")?,
            binding: binding.clone(),
            writer: Some(node.into()),
            subject: subject.into(),
        }))
    })
}

// Advance the external write fence before publishing the new route.
// Retrying a checkpoint is safe. A failed transfer never lowers the fence.
pub fn checkpoint(root: &Path, binding: &Binding, subject: &str, publish: bool) -> Result<u64> {
    transact(root, binding, publish, |last| {
        let row = last.ok_or("no state to transfer")?;
        let next = binding
            .generation
            .get()
            .checked_add(1)
            .ok_or("no next generation")?;
        if row.generation == next && row.writer.is_none() && row.binding == *binding {
            return Ok(None);
        }
        if !publish
            || row.generation != binding.generation.get()
            || row.writer.is_some() && row.binding != *binding
        {
            return Err("checkpoint missing or stale".into());
        }
        Ok(Some(Record {
            binding: binding.clone(),
            generation: next,
            value: row.value,
            writer: None,
            subject: subject.into(),
        }))
    })
}

// Only the fault trial requests a deliberately non-cooperative image
// poll. No lock is held and no invocation is spawned outside the caller.
pub async fn wait_at_gate(
    ctx: &plugin_sdk::Ctx<'_, plugin_sdk::Call>,
    root: &Path,
    node: &str,
    binding: &Binding,
    owner_thread: bool,
) -> Result<()> {
    let gate = root.join("hold");
    if fs::read_to_string(&gate).ok() != Some(format!("{node}:{}", binding.key.key)) {
        return Ok(());
    }
    fs::write(root.join("inside"), encode(binding)?.to_string()).map_err(|e| e.to_string())?;
    let limit = Instant::now() + Duration::from_secs(12);
    while gate.exists() {
        if Instant::now() >= limit {
            return Err("poll gate timeout".into());
        }
        if owner_thread {
            std::thread::sleep(Duration::from_millis(4));
        } else {
            ctx.sleep(Duration::from_millis(4)).await?;
        }
    }
    Ok(())
}
