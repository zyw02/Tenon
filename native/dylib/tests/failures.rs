mod support;
use kernel::{Kernel, KernelBuilder, Target};
use plugin_dylib_host::{Host, Tool};
use std::{ffi::CString, fs, os::unix::fs::MetadataExt, path::Path, sync::Arc, time::Duration};
use support::*;

fn quarantined(h: &Host) -> String {
    let r = h.report();
    assert_eq!(r.live.len(), 1, "{r:?}");
    assert_eq!(r.unmapped, 0, "{r:?}");
    assert!(r.bytes > 0 && r.live[0].retiring);
    let why = r.live[0].quarantine.as_ref().unwrap();
    assert!(why.contains("restart_required"), "{why}");
    why.clone()
}

fn reject_again(h: &Host, id: &'static str, img: &Path, dir: &Path) {
    let mut b = KernelBuilder::new();
    h.register(&mut b, id, true).unwrap();
    let k = b.build();
    let err = k
        .set_target(
            SCOPE,
            Target::new(&[selection(id, img, dir.to_str().unwrap())]),
        )
        .unwrap_err();
    assert!(format!("{err:?}").contains("quarantined"), "{err:?}");
}

fn withdraw(k: &Kernel) {
    let _ = k.set_target(SCOPE, Target::from_ids(&[]));
    assert_eq!(k.collect_retired(WAIT).pending, 0);
}

fn delayed_exit(id: &'static str, flag: &str, entered: &str, release: &str) {
    let lab = Lab::new();
    let img = lab.build("traced.rs", id);
    let dir = img.parent().unwrap();
    mark(dir, flag);
    use plugin_dylib_host::{ImageStage, ImageTimeout, ImageTimeouts};
    let budget = Duration::from_millis(300);
    let h = Host::new_with_timeouts(
        BUDGET,
        2,
        ImageTimeouts {
            startup: WAIT,
            activation: WAIT,
            retirement: budget,
        },
    )
    .unwrap();
    let mut b = KernelBuilder::new();
    h.register(&mut b, id, true).unwrap();
    let k = b.build();
    set(&k, id, &img, dir.to_str().unwrap());
    watch(dir, "job-start");
    let inode = h.report().live[0].inode.unwrap();
    withdraw(&k);
    watch(dir, entered);
    assert_eq!(
        h.retirement_timeout(h.report().live[0].serial),
        Some(ImageTimeout {
            stage: ImageStage::Join,
            budget
        })
    );
    assert!(quarantined(&h).contains("join timeout"));
    assert!(mapped(inode));
    if flag == "delay-tls" {
        // Zero counters alone would have permitted premature close.
        assert_eq!(h.report().live[0].outstanding, [0; 5]);
    }
    mark(dir, release);
    watch(dir, "owner-tls");
    wait(|| h.report().live[0].outstanding == [0; 5]);
    std::thread::sleep(Duration::from_millis(50));
    assert!(mapped(inode));
    assert!(quarantined(&h).contains("join timeout"));
    reject_again(&h, id, &img, dir);
    reject_again(&Host::new(BUDGET, 2, WAIT).unwrap(), id, &img, dir);
}

#[test]
fn late_thread_local_destructor_cannot_reauthorize_close() {
    delayed_exit("tls-timeout", "delay-tls", "tls-enter", "allow-tls");
}
#[test]
fn late_background_job_cannot_reauthorize_close() {
    delayed_exit("job-timeout", "delay-job", "job-wait", "allow-job");
}

#[test]
fn stop_error_or_job_failure_never_releases_code_or_budget() {
    let lab = Lab::new();
    let img = lab.build("traced.rs", "errors");
    for id in ["fail-stop", "job-error"] {
        let dir = lab.0.join(id);
        fs::create_dir(&dir).unwrap();
        mark(&dir, id);
        let (k, h) = host(id, true);
        set(&k, id, &img, dir.to_str().unwrap());
        watch(&dir, "job-start");
        let inode = h.report().live[0].inode.unwrap();
        withdraw(&k);
        assert!(mapped(inode));
        assert!(quarantined(&h).contains("error"));
        assert_order(
            &dir,
            &[
                "job-end",
                "job-tls",
                "hook-drop",
                "stop",
                "plugin-drop",
                "owner-tls",
            ],
        );
        reject_again(&h, id, &img, &dir);
    }
}

#[test]
fn plugin_panic_payload_is_disposed_while_code_is_loaded() {
    let lab = Lab::new();
    let img = lab.build("traced.rs", "panic");
    let dir = img.parent().unwrap();
    let (k, h) = host("panic", true);
    set(&k, "panic", &img, dir.to_str().unwrap());
    watch(dir, "job-start");
    let result = k
        .service_named::<Tool>(SCOPE, "panic")
        .unwrap()
        .call(|p, _| p.call(request("panic")))
        .unwrap();
    assert!(result.is_err());
    withdraw(&k);
    assert!(quarantined(&h).contains("panicked"));
    assert_order(
        dir,
        &["call", "future-drop", "panic-payload-drop", "owner-tls"],
    );
    assert!(mapped(h.report().live[0].inode.unwrap()));
}

#[test]
fn real_arc_and_loader_reference_outlive_withdrawal_without_false_success() {
    let lab = Lab::new();
    let img = lab.build("raw.rs", "witness");
    let (k, h) = host("raw-witness", true);
    set(&k, "raw-witness", &img, "");
    let inode = h.report().live[0].inode.unwrap();
    let path = fs::read_dir("/proc/self/fd")
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| {
            fs::metadata(p).is_ok_and(|m| m.ino() == inode)
                && fs::read_link(p).is_ok_and(|s| s.to_string_lossy().contains("plugin-rust-"))
        })
        .unwrap();
    let file = CString::new(path.to_str().unwrap()).unwrap();
    // SAFETY: test-only audited fixture. Acquire a real extra RTLD reference
    // before requesting a Rust closure. No ABI object outlives that reference.
    let extra = unsafe { libc::dlopen(file.as_ptr(), libc::RTLD_NOLOAD | libc::RTLD_NOW) };
    assert!(!extra.is_null());
    {
        type Raw = fn() -> Arc<dyn Fn() -> &'static str + Send + Sync>;
        // SAFETY: the fixture exports this exact test signature. Keep the
        // independent linker reference until all Rust values below are gone.
        let ptr = unsafe { libc::dlsym(extra, c"raw_for_test".as_ptr()) };
        assert!(!ptr.is_null());
        let raw = unsafe { std::mem::transmute::<*mut libc::c_void, Raw>(ptr) };
        let callback = raw();
        let escaped = callback.clone();
        drop(callback);
        withdraw(&k);
        assert_eq!(h.report().live[0].outstanding, [0; 5]);
        assert!(quarantined(&h).contains("dlclose succeeded but image still mapped"));
        assert!(mapped(inode));
        let label = escaped();
        assert_eq!(label, "ordinary Rust closure in witness");
        let mut info: libc::Dl_info = unsafe { std::mem::zeroed() };
        // SAFETY: the string is live, and belongs to the pinned fixture.
        assert_ne!(unsafe { libc::dladdr(label.as_ptr().cast(), &mut info) }, 0);
        assert_eq!(
            unsafe { std::ffi::CStr::from_ptr(info.dli_fname) },
            file.as_c_str()
        );
        drop(escaped);
    }
    // SAFETY: no Rust value from the fixture remains; release our extra ref.
    assert_eq!(unsafe { libc::dlclose(extra) }, 0);
    assert!(!mapped(inode));
    // A late disappearance is not retroactive proof that the host owned it.
    assert!(quarantined(&h).contains("still mapped"));
    reject_again(&h, "raw-witness", &img, &lab.0);
}
