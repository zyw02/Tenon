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
    let mut b = Host::start(Some(open("test")?)).await?;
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
    let first = host.load("provider-v1").await?;
    assert_eq!(first.selected, "site-provider");
    assert!(!first.replaced);
    assert_eq!(host.services()[0].key, "site.labels");
    assert_eq!(
        host.call("site.labels", "lookup", json!(42)).await?,
        "site-42"
    );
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
    assert!(host.load("provider-v2").await?.replaced);
    assert_eq!(
        host.call("site.labels", "lookup", json!(42)).await?,
        "updated-42"
    );
    assert_eq!(host.status().unmapped, 1);
    host.remove("site-provider").await?;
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
