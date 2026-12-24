#![cfg(all(target_os = "linux", target_env = "gnu"))]

use aios_native::{Instance, Loader, Result};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::thread;
use std::time::{Duration, Instant};

struct Fixture {
    path: PathBuf,
    digest: String,
}

fn root() -> &'static Path {
    static ROOT: OnceLock<PathBuf> = OnceLock::new();
    ROOT.get_or_init(|| {
        let root =
            Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("sdk-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let ok = Command::new("rustc")
            .args([
                "--edition=2024",
                "--crate-type=rlib",
                "--crate-name=plugin_native_abi",
                "sdk/src/lib.rs",
                "-o",
            ])
            .arg(root.join("libsdk.rlib"))
            .status()
            .unwrap();
        assert!(ok.success());
        root
    })
}

fn library(pinned: bool) -> &'static Fixture {
    static GOOD: OnceLock<Fixture> = OnceLock::new();
    static PINNED: OnceLock<Fixture> = OnceLock::new();
    let slot = if pinned { &PINNED } else { &GOOD };
    slot.get_or_init(|| {
        let path = root().join(if pinned { "pinned.so" } else { "normal.so" });
        let mut cmd = Command::new("rustc");
        cmd.args(["--edition=2024", "--crate-type=cdylib", "--extern"])
            .arg(format!(
                "plugin_native_abi={}",
                root().join("libsdk.rlib").display()
            ));
        if pinned {
            cmd.arg("-Clink-arg=-Wl,-z,nodelete");
        }
        assert!(
            cmd.args(["-Cstrip=symbols", "tests/fixtures/lifecycle.rs", "-o"])
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );
        let bytes = fs::read(&path).unwrap();
        let digest = ring::digest::digest(&ring::digest::SHA256, &bytes)
            .as_ref()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        Fixture { path, digest }
    })
}

fn dir() -> PathBuf {
    static COUNT: AtomicUsize = AtomicUsize::new(0);
    let d = root().join(COUNT.fetch_add(1, Ordering::Relaxed).to_string());
    fs::create_dir_all(&d).unwrap();
    d
}

fn open(loader: &Loader, dir: &Path, pinned: bool) -> Result<Instance> {
    let lib = library(pinned);
    // SAFETY: built above from the audited thread-confined fixture and SDK.
    unsafe {
        loader.load(
            "fixture",
            File::open(&lib.path).unwrap(),
            &lib.digest,
            dir.as_os_str().as_encoded_bytes().to_vec(),
        )
    }
}

fn loader() -> Loader {
    Loader::new(8 * 1024 * 1024, 2, Duration::from_secs(3)).unwrap()
}

fn is_mapped(inode: u64) -> bool {
    fs::read_to_string("/proc/self/maps")
        .unwrap()
        .lines()
        .any(|l| {
            l.contains("/memfd:aios-native-")
                && l.split_whitespace().nth(4).unwrap().parse::<u64>().unwrap() == inode
        })
}

fn wait(check: impl Fn() -> bool) {
    let start = Instant::now();
    while !check() {
        assert!(start.elapsed() < Duration::from_secs(5));
        thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn unregister_waits_for_the_active_call_tasks_and_thread_local_destructors() {
    let loader = loader();
    let path = dir();
    let instance = Arc::new(open(&loader, &path, false).unwrap());
    let inode = loader.report().live[0].inode.unwrap();
    let inside = instance.clone();
    let call = thread::spawn(move || inside.call("wait", vec![42], &|| false));
    wait(|| path.join("entered").exists());
    let closing = instance.clone();
    let stop = thread::spawn(move || closing.shutdown());
    wait(|| loader.report().live[0].retiring);
    assert!(is_mapped(inode));
    assert!(
        instance
            .call("echo", vec![], &|| false)
            .unwrap_err()
            .contains("retired")
    );
    assert!(instance.shutdown().unwrap_err().contains("pending"));
    assert!(!path.join("events").exists());
    fs::write(path.join("resume"), b"").unwrap();
    assert_eq!(call.join().unwrap().unwrap(), vec![42]);
    stop.join().unwrap().unwrap();
    assert!(!is_mapped(inode));
    assert_eq!(
        fs::read_to_string(path.join("events")).unwrap(),
        "return\ntask\nstop\ndrop\ntls\n"
    );
    assert!(instance.call("echo", vec![], &|| false).is_err());
    instance.shutdown().unwrap();
    assert_eq!(loader.report().unmapped, 1);
    assert!(loader.report().live.is_empty());
}

#[test]
fn identical_files_do_not_alias_and_budget_recovers() {
    let loader = loader();
    let first = open(&loader, &dir(), false).unwrap();
    let second = open(&loader, &dir(), false).unwrap();
    let live = loader.report().live;
    let a = live[0].inode.unwrap();
    let b = live[1].inode.unwrap();
    assert_ne!(a, b);
    assert!(is_mapped(a) && is_mapped(b));
    assert!(
        open(&loader, &dir(), false)
            .err()
            .unwrap()
            .contains("budget")
    );
    drop(first);
    assert!(!is_mapped(a) && is_mapped(b));
    let third = open(&loader, &dir(), false).unwrap();
    assert_eq!(
        second.call("echo", vec![3, 4], &|| false).unwrap(),
        vec![3, 4]
    );
    drop(second);
    drop(third);
    assert_eq!(loader.report().bytes, 0);
    assert_eq!(loader.report().unmapped, 3);
}

#[test]
fn cancelled_call_returns_before_cleanup() {
    let loader = loader();
    let path = dir();
    let instance = open(&loader, &path, false).unwrap();
    let cancelled = AtomicBool::new(false);
    thread::scope(|s| {
        let call = s.spawn(|| instance.call("wait", vec![], &|| cancelled.load(Ordering::Acquire)));
        wait(|| path.join("entered").exists());
        cancelled.store(true, Ordering::Release);
        assert_eq!(call.join().unwrap().unwrap(), b"cancelled");
    });
    instance.shutdown().unwrap();
    assert_eq!(loader.report().unmapped, 1);
}

#[test]
fn timed_out_probe_cancels_the_request_before_unloading() {
    let loader = Loader::new(8 * 1024 * 1024, 2, Duration::from_millis(250)).unwrap();
    let path = dir();
    let plugin = open(&loader, &path, false).unwrap();
    assert!(
        plugin
            .probe("wait", vec![])
            .unwrap_err()
            .contains("timed out")
    );
    plugin.shutdown().unwrap();
    assert_eq!(
        fs::read_to_string(path.join("events")).unwrap(),
        "return\ntask\nstop\ndrop\ntls\n"
    );
    assert_eq!(loader.report().unmapped, 1);
}

#[test]
fn failed_task_keeps_the_image_and_its_budget_quarantined() {
    let loader = loader();
    let path = dir();
    fs::write(path.join("panic-task"), b"").unwrap();
    let instance = open(&loader, &path, false).unwrap();
    let bytes = loader.report().bytes;
    assert!(
        instance
            .shutdown()
            .unwrap_err()
            .contains("background task panicked")
    );
    assert_eq!(loader.report().bytes, bytes);
    assert!(is_mapped(loader.report().live[0].inode.unwrap()));
    assert!(
        loader
            .check_detached("fixture")
            .unwrap_err()
            .contains("restart_required")
    );
}

#[test]
fn byte_budget_and_integrity_reject_before_start_and_return_the_reservation() {
    let path = dir();
    let lib = library(false);
    let size = fs::metadata(&lib.path).unwrap().len();
    let loader = Loader::new(size - 1, 2, Duration::from_secs(3)).unwrap();
    assert!(
        open(&loader, &path, false)
            .err()
            .unwrap()
            .contains("budget")
    );
    assert_eq!(loader.report().bytes, 0);
    let loader = Loader::new(size, 2, Duration::from_secs(3)).unwrap();
    // SAFETY: the only bytes supplied are our audited fixture. Deliberately
    // give it an incorrect checksum to test rejection before dlopen.
    let error = unsafe {
        loader.load(
            "fixture",
            File::open(&lib.path).unwrap(),
            &"0".repeat(64),
            path.as_os_str().as_encoded_bytes().to_vec(),
        )
    }
    .err()
    .unwrap();
    assert!(error.contains("SHA-256"));
    assert_eq!(loader.report().bytes, 0);
    assert_eq!(loader.report().unmapped, 0);
    assert!(!path.join("events").exists());
    let plugin = open(&loader, &path, false).unwrap();
    assert_eq!(loader.report().bytes, size);
    plugin.shutdown().unwrap();
    assert_eq!(loader.report().bytes, 0);
}

#[test]
fn failed_start_also_drains_and_unmaps() {
    let loader = loader();
    let path = dir();
    fs::write(path.join("fail-start"), b"").unwrap();
    assert!(
        open(&loader, &path, false)
            .err()
            .unwrap()
            .contains("start rejected")
    );
    assert_eq!(
        fs::read_to_string(path.join("events")).unwrap(),
        "task\ntls\n"
    );
    assert!(loader.report().live.is_empty());
    assert_eq!(loader.report().unmapped, 1);
}

#[test]
fn failed_stop_fences_reloads_without_closing() {
    let loader = loader();
    let path = dir();
    fs::write(path.join("fail-stop"), b"").unwrap();
    let plugin = open(&loader, &path, false).unwrap();
    assert!(plugin.shutdown().unwrap_err().contains("stop failed"));
    assert!(plugin.shutdown().is_err());
    assert!(loader.check_detached("fixture").is_err());
    assert!(
        open(&loader, &dir(), false)
            .err()
            .unwrap()
            .contains("quarantined")
    );
    let report = loader.report();
    assert_eq!(report.unmapped, 0);
    assert!(report.live[0].quarantine.is_some());
    assert!(is_mapped(report.live[0].inode.unwrap()));
}

#[test]
fn nodelete_is_rejected_before_any_initialization() {
    let loader = loader();
    let path = dir();
    assert!(
        open(&loader, &path, true)
            .err()
            .unwrap()
            .contains("NODELETE")
    );
    assert!(!path.join("events").exists());
    assert!(loader.report().live.is_empty());
    assert_eq!(loader.report().unmapped, 0);
}

#[test]
fn a_second_loader_reference_is_detected_even_when_dlclose_returns_success() {
    use std::os::unix::fs::MetadataExt;
    let loader = loader();
    let plugin = open(&loader, &dir(), false).unwrap();
    let inode = loader.report().live[0].inode.unwrap();
    let path = fs::read_dir("/proc/self/fd")
        .unwrap()
        .flatten()
        .map(|fd| fd.path())
        .find(|p| {
            p.metadata().is_ok_and(|m| m.ino() == inode)
                && fs::read_link(p)
                    .is_ok_and(|target| target.to_string_lossy().contains("memfd:aios-native-"))
        })
        .unwrap();
    let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: NOLOAD only takes a second reference to our existing fixture.
    let extra = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOLOAD | libc::RTLD_NOW) };
    assert!(!extra.is_null());
    assert!(plugin.shutdown().unwrap_err().contains("still mapped"));
    let report = loader.report();
    assert_eq!(report.unmapped, 0);
    assert!(is_mapped(report.live[0].inode.unwrap()));
    assert!(loader.check_detached("fixture").is_err());
    // SAFETY: drop the test's reference after the plugin thread has joined.
    assert_eq!(unsafe { libc::dlclose(extra) }, 0);
    assert!(!is_mapped(inode));
    // The host cannot infer permission to resume from a later disappearance.
    assert!(loader.check_detached("fixture").is_err());
}

#[test]
fn timeouts_never_authorize_unmapping() {
    for delay in ["hold-tls", "hold-stop", "hold-start"] {
        let loader = Loader::new(8 * 1024 * 1024, 2, Duration::from_millis(250)).unwrap();
        let path = dir();
        fs::write(path.join(delay), b"").unwrap();
        let error = if delay == "hold-start" {
            open(&loader, &path, false).err().unwrap()
        } else {
            open(&loader, &path, false).unwrap().shutdown().unwrap_err()
        };
        assert!(
            error.contains("timed out") && error.contains("restart_required"),
            "{error}"
        );
        assert!(is_mapped(loader.report().live[0].inode.unwrap()));
        fs::write(path.join("resume"), b"").unwrap();
        wait(|| fs::read_to_string(path.join("events")).is_ok_and(|s| s.ends_with("tls\n")));
        assert!(is_mapped(loader.report().live[0].inode.unwrap()));
        assert!(loader.check_detached("fixture").is_err());
        assert_eq!(loader.report().unmapped, 0);
    }
}

#[test]
fn bounded_frame_and_plugin_panic_do_not_unwind_across_abi() {
    let loader = loader();
    let instance = open(&loader, &dir(), false).unwrap();
    assert!(
        instance
            .call("large", vec![], &|| false)
            .unwrap_err()
            .contains("limit")
    );
    assert!(
        instance
            .call("panic", vec![], &|| false)
            .unwrap_err()
            .contains("panicked")
    );
    assert!(
        instance
            .call("echo", vec![], &|| false)
            .unwrap_err()
            .contains("requires replacement")
    );
    instance.shutdown().unwrap();
    assert_eq!(loader.report().unmapped, 1);
}
