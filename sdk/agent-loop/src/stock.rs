//! Read-only tool for a trusted, immutable fixture directory.
//! The host bounds file work for all sessions. No semaphore per plugin.
use crate::{contracts::*, reentrant};
use plugin_sdk::prelude::*;
use serde_json::{Value, json};
use std::io::Read as IoRead;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

/// Passive observation only. This never grants permits or modifies the queue.
#[derive(Debug, Default)]
pub struct Meter {
    entered: AtomicUsize,
    active: AtomicUsize,
    peak: AtomicUsize,
}
impl Meter {
    fn enter(&self) -> Active<'_> {
        self.entered.fetch_add(1, Relaxed);
        self.peak
            .fetch_max(1 + self.active.fetch_add(1, Relaxed), Relaxed);
        Active(self)
    }
    pub fn snapshot(&self) -> (usize, usize, usize) {
        (
            self.entered.load(Relaxed),
            self.active.load(Relaxed),
            self.peak.load(Relaxed),
        )
    }
}
struct Active<'a>(&'a Meter);
impl Drop for Active<'_> {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Relaxed);
    }
}

pub fn manifest() -> Manifest {
    reentrant("tool-fs").provide::<StockService>(0)
}

#[derive(Clone)]
pub struct Files {
    pub directory: PathBuf,
    pub meter: Arc<Meter>,
    /// Optional injected latency for the remote-storage control experiment.
    pub extra_delay: Duration,
}

pub struct FilePlugin;
impl Plugin for FilePlugin {
    type Config = Files;
    async fn apply(&self, ctx: &mut Ctx<'_, Setup>, files: &Files) -> StartResult {
        let mut read = files.clone();
        read.directory = tokio::fs::canonicalize(&files.directory).await?;
        if !read.directory.is_dir() {
            return Err("not a fixture directory".into());
        }
        ctx.provide::<StockService>(read)
    }
}
plugin_sdk::export_plugin!(manifest, || FilePlugin, config = Files);

pub fn belongs(order: Order, path: &str) -> bool {
    let Some((ticket, i)) = parse_name(path) else {
        return false;
    };
    ticket == order.ticket && i < order.parts
}

fn parse_name(path: &str) -> Option<(u32, u8)> {
    let (a, b) = path
        .strip_prefix("stock-")?
        .strip_suffix(".txt")?
        .split_once('-')?;
    let (ticket, i) = (a.parse::<u32>().ok()?, b.parse::<u8>().ok()?);
    (path == format!("stock-{ticket}-{i}.txt")).then_some((ticket, i))
}

// One submission to the host's existing blocking pool for the whole small
// regular-file operation. Cancelling a queued job prevents its later start.
// Once started the OS read is not interruptible. It owns only the path.
struct AbortQueued(tokio::task::AbortHandle);
impl Drop for AbortQueued {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn read_small_file(path: PathBuf) -> Result<(PathBuf, String)> {
    let job = tokio::task::spawn_blocking(move || read_checked(&path).map(|s| (path, s)));
    let _abort = AbortQueued(job.abort_handle());
    job.await?
}

fn read_checked(path: &Path) -> Result<String> {
    const MAX: u64 = 65536;
    // Only open a direct, regular child. The fixture root is fixed by the host.
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt;
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    #[cfg(not(unix))]
    if std::fs::symlink_metadata(path)?.is_symlink() {
        return Err("links are not inventory files".into());
    }
    let file = opts.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > MAX {
        return Err("expected a small regular inventory file".into());
    }
    let mut data = String::with_capacity(meta.len() as usize);
    file.take(MAX + 1).read_to_string(&mut data)?;
    if data.len() > MAX as usize {
        return Err("inventory file grew past the read limit".into());
    }
    Ok(data)
}

impl Stock for Files {
    async fn read(&self, ctx: &Ctx<'_, Call>, input: Read) -> Result<Value> {
        let _reading = self.meter.enter();
        if input.offset == 0
            || !(1..=2000).contains(&input.limit)
            || parse_name(&input.file_path).is_none()
        {
            return Err("invalid read request".into());
        }
        let path = self.directory.join(input.file_path);
        if !self.extra_delay.is_zero() {
            tokio::time::sleep(self.extra_delay).await;
        }
        if ctx.cancelled() {
            return Err("read cancelled".into());
        }
        let (path, text) = read_small_file(path).await?;
        let lines: Vec<_> = text
            .lines()
            .enumerate()
            .skip((input.offset - 1) as usize)
            .take(input.limit as usize)
            .map(|(i, s)| json!({"number": i+1, "text": s}))
            .collect();
        Ok(
            json!({"path": path, "offset": input.offset, "lines": lines, "totalLines": text.lines().count()}),
        )
    }
}

pub fn prices_manifest() -> Manifest {
    reentrant("price-book").provide::<PricesService>(0)
}

pub struct Book(pub Arc<[u32]>);
impl Prices for Book {
    async fn lookup(&self, input: Price) -> Result<Value> {
        let cents = self.0.get(input.sku as usize).ok_or("unknown sku")?;
        Ok(json!({"cents": cents}))
    }
}
