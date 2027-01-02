//! Consumer-facing lifecycle tests. No plugin SDK or CLI internals required.
use plugin_host::{Host, PluginSource, Result};
use std::fs;

#[tokio::test]
async fn empty_host_does_not_scan_or_take_over_the_callers_executor() -> Result<()> {
    let mut host = Host::start(None).await?;
    let before = host.status();
    assert_eq!((before.loaded, before.unmapped), (0, 0));
    assert!(before.selected.is_empty());
    assert!(host.services().is_empty());
    assert!(host.load("unknown").await.is_err());
    assert!(host.remove("unknown").await.is_err());
    assert_eq!(host.status(), before);
    host.shutdown().await?;
    host.shutdown().await?;
    assert_eq!(host.status(), before);
    assert_eq!(tokio::spawn(async { 42 }).await?, 42);
    Ok(())
}

#[tokio::test]
async fn configured_hosts_validate_admission_and_stop_independently() -> Result<()> {
    let base = std::env::temp_dir().join(format!("kernel-embed-{}", std::process::id()));
    fs::DirBuilder::new().create(&base)?;
    struct Temp(std::path::PathBuf);
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let dir = Temp(base);
    let profile = dir.0.join("profiles/test");
    fs::create_dir_all(&profile)?;
    let path = profile.join("profile.json");
    // SAFETY: private test directory, no approved artifacts or external inputs.
    let open = |profile| unsafe { PluginSource::trusted(&dir.0, profile) };
    assert!(open("../test").is_err());
    assert!(Host::start(Some(open("missing")?)).await.is_err());
    fs::write(&path, r#"[{"id":"a","name":"a"},{"id":"a","name":"b"}]"#)?;
    assert!(Host::start(Some(open("test")?)).await.is_err());
    fs::write(&path, r#"[{"id":"a","name":"missing","disabled":true}]"#)?;
    let mut a = Host::start(Some(open("test")?)).await?;
    assert!(a.diagnostics()?.get("execution").is_none());
    // Host-wide limits are independent of Bridge and take effect only at startup.
    fs::write(
        &path,
        r#"{"plugins":[],"execution":{"blockingWorkers":2,"queueCapacity":0,"queueBytes":12}}"#,
    )?;
    assert!(PluginSource::check_profile(&dir.0, "test").is_err());
    for invalid in [0, 3] {
        let profile = serde_json::json!({"plugins": [], "execution": {
            "blockingWorkers": 2, "blockingWorkersPerProvider": invalid,
            "queueCapacity": 3, "queueBytes": 4096
        }});
        fs::write(&path, profile.to_string())?;
        assert!(PluginSource::check_profile(&dir.0, "test").is_err());
    }
    fs::write(
        &path,
        r#"{"plugins":[{"id":"a","name":"missing","disabled":true}],
        "execution":{"blockingWorkers":2,"blockingWorkersPerProvider":1,"queueCapacity":3,"queueBytes":4096}}"#,
    )?;
    let mut b = Host::start(Some(open("test")?)).await?;
    let budget = &b.diagnostics()?["execution"];
    assert_eq!(budget["blockingWorkers"], 2);
    assert_eq!(budget["blockingWorkersPerProvider"], 1);
    assert_eq!(budget["queueCapacity"], 3);
    assert_eq!(budget["queueBytes"], 4096);
    assert_eq!(budget["threads"], 0);
    assert!(a.diagnostics()?.get("execution").is_none());
    assert!(a.load("../missing").await.is_err());
    assert!(a.load("missing").await.is_err());
    a.shutdown().await?;
    assert!(
        a.load("missing")
            .await
            .unwrap_err()
            .to_string()
            .contains("stopped")
    );
    assert!(
        !b.load("missing")
            .await
            .unwrap_err()
            .to_string()
            .contains("stopped")
    );
    assert!(
        b.command("status").await?["mapped"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    b.shutdown().await
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn diagnostics_observe_both_live_threads_and_children() -> Result<()> {
    use std::process::{Command, Stdio};

    let mut host = Host::start(None).await?;
    let raw = fs::read("/proc/thread-self/comm")?;
    let this_thread = String::from_utf8_lossy(raw.strip_suffix(b"\n").unwrap_or(&raw));
    // Keep one real child alive until the snapshot is taken. Waiting closes
    // our pipe so cat exits even if collecting the diagnostics failed.
    let child = Command::new("cat")
        .args(["/proc/self/stat", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let snapshot = host.diagnostics();
    let output = child.wait_with_output()?;
    assert!(output.status.success());
    host.shutdown().await?;
    let snapshot = snapshot?;
    assert!(
        snapshot["threads"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t == this_thread.as_ref())
    );
    // Child::id() can refer to a different PID namespace than this procfs.
    // An incomplete scan has an explicit null result, never an empty list.
    if snapshot["children_scan_ok"].as_bool().unwrap() {
        let stat = String::from_utf8_lossy(&output.stdout);
        let pid = stat.split_whitespace().next().unwrap();
        assert!(
            snapshot["children"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p == pid)
        );
    } else {
        assert!(snapshot["children"].is_null());
    }
    Ok(())
}

/// The driver compiles two SDK plugins and compares the linked ABI with the
/// application build before running this test. No CLI, child host or stdin.
#[tokio::test]
#[ignore = "requires a prepared integration fixture in PLUGIN_TEST_IMAGES"]
async fn embedded_hot_swap() -> Result<()> {
    use serde_json::json;
    let dir = std::env::var_os("PLUGIN_TEST_IMAGES").expect("missing PLUGIN_TEST_IMAGES");
    // SAFETY: the isolated driver reviews and approves only local test images.
    let source = unsafe { PluginSource::trusted(dir, "embedded")? };
    let mut host = Host::start(Some(source)).await?;
    assert!(host.services().is_empty());
    use plugin_host::UpdateStage::{Completed, NotApplicable};
    let (first, initial) = host.load_with_receipt("provider-v1").await?;
    assert_eq!(initial.publication, Completed);
    assert_eq!(initial.retirement, NotApplicable);
    assert_eq!(initial.release, NotApplicable);
    assert_eq!(initial.revision, first.revision);
    assert_eq!(initial.observed_revision, host.observed_revision());
    assert_eq!(initial.current, host.inspect("site-provider")?.current);
    assert_eq!(first.selected, "site-provider");
    assert!(!first.replaced);
    assert_eq!(host.services()[0].key, "site.labels");
    let (label, call) = host
        .call_with_receipt("site.labels", "lookup", json!(42))
        .await?;
    assert_eq!(label, "site-42");
    assert_eq!(call.retirement, NotApplicable);
    assert!(call.cleanup_error.is_none());
    let active = host.status();
    assert_eq!(active.loaded, 1);
    assert!(!host.load("provider-v1").await?.replaced);
    assert_eq!(host.status(), active);
    assert!(
        host.load("bad")
            .await
            .unwrap_err()
            .to_string()
            .contains("SHA-256 mismatch")
    );
    assert_eq!(host.status(), active);
    assert_eq!(
        host.call("site.labels", "lookup", json!(42)).await?,
        "site-42"
    );
    let plan = host.plan("provider-v2")?;
    let (swap, receipt) = host
        .load_if_with_receipt("provider-v2", &plan.token)
        .await?;
    assert!(swap.replaced);
    assert_eq!(receipt.current, host.inspect("site-provider")?.current);
    assert_eq!(receipt.publication, Completed);
    assert_eq!(receipt.retirement, Completed);
    assert_eq!(receipt.release, Completed);
    assert!(receipt.remaining_images.is_empty());
    assert!(
        host.load_if("provider-v2", &plan.token)
            .await
            .unwrap_err()
            .is::<plugin_host::StalePlan>()
    );
    assert_eq!(
        host.call("site.labels", "lookup", json!(42)).await?,
        "updated-42"
    );
    assert_eq!(host.status().unmapped, 1);
    let (revision, removed) = host.remove_with_receipt("site-provider").await?;
    assert_eq!(removed.revision, Some(revision));
    assert_eq!(removed.current, None);
    assert!(!removed.registered);
    assert_eq!(removed.retirement, Completed);
    assert_eq!(removed.release, Completed);
    let error = host.remove("site-provider").await.unwrap_err();
    let rejected = &error
        .downcast_ref::<plugin_host::RejectedUpdate>()
        .unwrap()
        .details;
    assert_eq!(rejected["published"], false);
    assert_eq!(rejected["publication"], "failed");
    assert!(host.services().is_empty());
    assert!(host.call("site.labels", "lookup", json!(42)).await.is_err());
    assert_eq!(host.status().loaded, 0);
    host.load("provider-v1").await?;
    assert_eq!(
        host.call("site.labels", "lookup", json!(42)).await?,
        "site-42"
    );
    host.shutdown().await?;
    let status = host.status();
    assert!(status.selected.is_empty());
    assert_eq!((status.loaded, status.unmapped), (0, 3));
    assert_eq!(tokio::spawn(async { 123 }).await?, 123);
    Ok(())
}
