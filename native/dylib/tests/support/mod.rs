#![allow(dead_code)]
use aios_kernel::{ComponentSelection, Kernel, KernelBuilder, Target};
use plugin_dylib_host::{Artifact, Host, Request, Tool};
use ring::digest::{SHA256, digest};
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicUsize, Ordering},
    thread,
    time::{Duration, Instant},
};

static NEXT: AtomicUsize = AtomicUsize::new(0);
pub const SCOPE: &str = "app";
pub const WAIT: Duration = Duration::from_secs(4);
pub const BUDGET: u64 = 32 * 1024 * 1024;

pub struct Lab(pub PathBuf);
impl Lab {
    pub fn new() -> Self {
        let dir = env::temp_dir().join(format!(
            "aios-rust-dylib-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }
    pub fn compiler(&self, source: &str, version: &str) -> (PathBuf, Command) {
        let dir = self.0.join(version);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("librust_plugin.so");
        let here = env::current_exe().unwrap();
        let sdk = here.parent().unwrap().join("libplugin_abi.so");
        assert!(sdk.is_file(), "{sdk:?}");
        let mut cmd = Command::new("rustc");
        cmd.args([
            "--edition=2024",
            "--crate-type=dylib",
            "--crate-name=rust_plugin",
            "-Cprefer-dynamic",
            "-Cpanic=unwind",
            if cfg!(debug_assertions) {
                "-Copt-level=0"
            } else {
                "-Copt-level=3"
            },
            "--extern",
        ])
        .arg(format!("plugin_abi={}", sdk.display()))
        .arg("-L")
        .arg(format!("dependency={}", here.parent().unwrap().display()))
        .env("VERSION", version)
        .arg(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures")
                .join(source),
        )
        .arg("-o")
        .arg(&path);
        (path, cmd)
    }
    pub fn build(&self, source: &str, version: &str) -> PathBuf {
        let (path, mut cmd) = self.compiler(source, version);
        let result = cmd.output().unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        path
    }
}
impl Drop for Lab {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub fn artifact(path: &Path, config: &str) -> Artifact {
    let hash = digest(&SHA256, &fs::read(path).unwrap());
    // SAFETY: local build of a fixed reviewed fixture. Tampering tests only
    // mutate data rejected by preflight, never execute an unreviewed object.
    unsafe {
        Artifact::approved(
            path.into(),
            hash.as_ref().try_into().unwrap(),
            config.into(),
        )
    }
}
pub fn selection(id: &'static str, image: &Path, config: &str) -> ComponentSelection<'static> {
    ComponentSelection::configured_value(id, artifact(image, config))
}
pub fn host(id: &'static str, after: bool) -> (Kernel, Host) {
    let h = Host::new(BUDGET, 3, WAIT).unwrap();
    let mut b = KernelBuilder::new();
    h.register(&mut b, id, after).unwrap();
    (b.build(), h)
}
pub fn set(k: &Kernel, id: &'static str, path: &Path, config: &str) -> u64 {
    k.set_target(SCOPE, Target::new(&[selection(id, path, config)]))
        .unwrap()
        .revision
}
pub fn collect(k: &Kernel) {
    let reap = k.collect_retired(WAIT);
    assert_eq!(reap.pending, 0, "{reap:?}");
    assert!(
        reap.cleaned
            .iter()
            .all(|c| c.failures.is_empty() && c.task_failures.is_empty()),
        "{reap:?}"
    );
}
pub fn unload(k: &Kernel, h: &Host) {
    k.set_target(SCOPE, Target::from_ids(&[])).unwrap();
    collect(k);
    let r = h.report();
    assert!(r.live.is_empty() && r.bytes == 0, "{r:?}");
}
pub fn request(text: &str) -> Request {
    Request {
        text: text.to_string(),
        call_id: "42".into(),
    }
}
pub fn call(k: &Kernel, id: &'static str, text: &str) -> String {
    let result = k
        .service_named::<Tool>(SCOPE, id)
        .unwrap()
        .call(|p, _| p.call(request(text)))
        .unwrap()
        .unwrap();
    assert_eq!(result.call_id, "42");
    result.text
}
pub fn wait(check: impl Fn() -> bool) {
    let start = Instant::now();
    while !check() {
        assert!(start.elapsed() < WAIT, "condition did not become true");
        thread::sleep(Duration::from_millis(3));
    }
}
pub fn mapped(inode: u64) -> bool {
    fs::read_to_string("/proc/self/maps")
        .unwrap()
        .lines()
        .any(|s| {
            s.contains("/memfd:aios-rust-")
                && s.split_whitespace()
                    .nth(4)
                    .is_some_and(|x| x.parse::<u64>() == Ok(inode))
        })
}

pub fn mark(dir: &Path, event: &str) {
    fs::write(dir.join(event), b"").unwrap();
}
pub fn events(dir: &Path) -> Vec<String> {
    fs::read_to_string(dir.join("events"))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}
pub fn seen(dir: &Path, event: &str) -> bool {
    events(dir).iter().any(|s| s == event)
}
pub fn watch(dir: &Path, event: &str) {
    wait(|| seen(dir, event));
}
pub fn assert_order(dir: &Path, names: &[&str]) {
    let ev = events(dir);
    let mut pos = 0;
    for item in names {
        assert_eq!(
            ev.iter().filter(|s| s.as_str() == *item).count(),
            1,
            "{item:?} {ev:?}"
        );
        let idx = ev.iter().position(|s| s == item).unwrap();
        assert!(idx >= pos, "event {item} out of order in {ev:?}");
        pos = idx + 1;
    }
}
